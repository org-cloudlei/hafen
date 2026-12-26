//! Networks and container networking end to end through [`Api::handle`], on the fake runtime
//! and the fake network driver.

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::fake::FakeNetwork;
use crate::containers::fake::FakeRuntime;
use crate::{Api, ApiRequest, Engine, SystemState};

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

struct Harness {
    api: Api<Running, FakeRuntime, crate::NoImageStore, FakeNetwork>,
    runtime: FakeRuntime,
    net: FakeNetwork,
}

fn harness() -> Harness {
    let runtime = FakeRuntime::default();
    let net = FakeNetwork::default();
    Harness {
        api: Api::with_network(
            hafen_core::host::Host::detect(),
            Running,
            runtime.clone(),
            net.clone(),
        ),
        runtime,
        net,
    }
}

impl Harness {
    async fn call(&self, request: ApiRequest) -> (StatusCode, Value) {
        let response = self.api.handle(request).await;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("infallible")
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn get(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::GET, target)).await
    }

    async fn post(&self, target: &str, body: &Value) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::POST, target).json(body))
            .await
    }

    async fn create(&self, name: &str, body: Value) -> (StatusCode, Value) {
        self.post(&format!("/v1.47/containers/create?name={name}"), &body)
            .await
    }

    async fn start(&self, reference: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(
            Method::POST,
            &format!("/containers/{reference}/start"),
        ))
        .await
    }

    async fn kill(&self, reference: &str) {
        let (status, body) = self
            .call(ApiRequest::new(
                Method::POST,
                &format!("/containers/{reference}/kill"),
            ))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// Creates and starts a container; returns its ID.
    async fn run(&self, name: &str, body: Value) -> String {
        let (status, created) = self.create(name, body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["Id"].as_str().expect("Id").to_owned();
        let (status, body) = self.start(&id).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        id
    }

    async fn inspect(&self, reference: &str) -> Value {
        let (status, body) = self.get(&format!("/containers/{reference}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn network(&self, name: &str, body: Value) -> String {
        let mut body = body;
        body["Name"] = json!(name);
        let (status, created) = self.post("/networks/create", &body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["Warning"], "");
        created["Id"].as_str().expect("Id").to_owned()
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "reads better with json! literals"
)]
fn sleep(extra: Value) -> Value {
    let mut body = json!({"Image": "alpine", "Cmd": ["sleep", "60"]});
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        body.extend(extra.clone());
    }
    body
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one container's whole network lifecycle"
)]
async fn default_bridge_with_published_ports() {
    let h = harness();
    let (status, created) = h
        .create(
            "web",
            sleep(json!({
                "ExposedPorts": {"443/tcp": {}},
                "HostConfig": {
                    "PortBindings": {
                        "80/tcp": [{"HostIp": "", "HostPort": "8080"}],
                        "53/udp": [{"HostIp": "127.0.0.1", "HostPort": "5353"}],
                    },
                    "PublishAllPorts": true,
                },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["Warnings"], json!([]), "ports are supported");
    let id = created["Id"].as_str().expect("Id").to_owned();
    let short = &id[..12];

    // Created: networks known, nothing allocated.
    let inspect = h.inspect("web").await;
    let settings = &inspect["NetworkSettings"];
    assert_eq!(settings["Ports"], json!({}));
    assert_eq!(settings["IPAddress"], "");
    assert_eq!(settings["Networks"]["bridge"]["IPAddress"], "");
    assert_eq!(
        inspect["Config"]["ExposedPorts"],
        json!({"443/tcp": {}, "53/udp": {}, "80/tcp": {}})
    );
    // The spec joins the sandbox's namespace and mounts its files.
    let spec = h.runtime.created(&id).expect("created").spec;
    assert!(
        spec["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .contains(&json!({"type": "network", "path": format!("/run/hafen/netns/{id}")}))
    );
    let mounts = spec["mounts"].as_array().expect("mounts");
    for (destination, file) in [
        ("/etc/resolv.conf", "resolv.conf"),
        ("/etc/hostname", "hostname"),
        ("/etc/hosts", "hosts"),
    ] {
        assert!(
            mounts.contains(&json!({
                "destination": destination, "type": "bind",
                "source": format!("/run/hafen/containers/{id}/{file}"),
                "options": ["rbind", "rprivate", "rw"],
            })),
            "{destination}"
        );
    }
    assert_eq!(
        inspect["ResolvConfPath"],
        format!("/run/hafen/containers/{id}/resolv.conf")
    );

    let (status, body) = h.start("web").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let sandbox = h.net.sandbox(&id).expect("sandbox");
    assert!(!sandbox.host_network && !sandbox.embedded_dns);
    assert_eq!(sandbox.endpoints.len(), 1);
    let endpoint = &sandbox.endpoints[0];
    assert_eq!(endpoint.bridge, "docker0");
    assert_eq!(endpoint.interface, "eth0");
    assert_eq!(endpoint.address.to_string(), "172.17.0.2");
    assert_eq!(endpoint.mac_address, "02:42:ac:11:00:02");
    assert!(endpoint.default_route);
    assert!(
        endpoint.dns_names.is_empty(),
        "no DNS on the default bridge"
    );
    assert_eq!(sandbox.hostname, format!("{short}\n"));
    assert!(sandbox.hosts.ends_with(&format!("172.17.0.2\t{short}\n")));
    assert_eq!(
        sandbox.resolv_conf,
        "# Generated by Hafen.\nnameserver 192.168.64.1\n"
    );
    let (target, _) = h.net.inner().published[&id].clone();
    assert_eq!(target.to_string(), "172.17.0.2");

    let inspect = h.inspect("web").await;
    let settings = &inspect["NetworkSettings"];
    assert_eq!(settings["IPAddress"], "172.17.0.2");
    assert_eq!(settings["IPPrefixLen"], 16);
    assert_eq!(settings["Gateway"], "172.17.0.1");
    assert_eq!(settings["MacAddress"], "02:42:ac:11:00:02");
    assert_eq!(settings["SandboxKey"], format!("/run/hafen/netns/{id}"));
    assert_eq!(settings["Networks"]["bridge"]["IPAddress"], "172.17.0.2");
    assert_eq!(settings["Networks"]["bridge"]["DNSNames"], Value::Null);
    assert_eq!(
        settings["Ports"],
        json!({
            "80/tcp": [
                {"HostIp": "0.0.0.0", "HostPort": "8080"},
                {"HostIp": "::", "HostPort": "8080"},
            ],
            "53/udp": [{"HostIp": "127.0.0.1", "HostPort": "5353"}],
            "443/tcp": [
                {"HostIp": "0.0.0.0", "HostPort": "32768"},
                {"HostIp": "::", "HostPort": "32768"},
            ],
        })
    );
    let (_, list) = h.get("/containers/json").await;
    let ports = list[0]["Ports"].as_array().expect("ports");
    assert_eq!(ports.len(), 5);
    assert!(
        ports.contains(
            &json!({"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"})
        )
    );
    assert_eq!(
        list[0]["NetworkSettings"]["Networks"]["bridge"]["IPAddress"],
        "172.17.0.2"
    );
    let (_, bridge) = h.get("/networks/bridge").await;
    assert_eq!(bridge["Containers"][&id]["IPv4Address"], "172.17.0.2/16");

    // The exit takes everything away again.
    h.kill("web").await;
    assert!(h.net.sandbox(&id).is_none());
    assert!(h.net.inner().published.is_empty());
    let inspect = h.inspect("web").await;
    assert_eq!(inspect["NetworkSettings"]["Ports"], json!({}));
    assert_eq!(inspect["NetworkSettings"]["IPAddress"], "");
    let (_, bridge) = h.get("/networks/bridge").await;
    assert_eq!(bridge["Containers"], json!({}));

    // A restart gets the next address (Docker's serial allocation).
    let (status, _) = h.start("web").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        h.inspect("web").await["NetworkSettings"]["IPAddress"],
        "172.17.0.3"
    );
}

#[tokio::test]
async fn user_networks_resolve_names() {
    let h = harness();
    let net = h.network("app", json!({})).await;
    let web = h
        .run(
            "web",
            sleep(json!({
                "HostConfig": {"NetworkMode": "app"},
                "NetworkingConfig": {"EndpointsConfig": {"app": {"Aliases": ["www"]}}},
            })),
        )
        .await;
    let client = h
        .run(
            "client",
            sleep(json!({"HostConfig": {"NetworkMode": "app", "Dns": ["1.1.1.1"]}})),
        )
        .await;
    let sandbox = h.net.sandbox(&web).expect("sandbox");
    assert!(sandbox.embedded_dns);
    assert_eq!(
        sandbox.resolv_conf,
        "# Generated by Hafen.\nnameserver 127.0.0.11\noptions ndots:0\n"
    );
    let endpoint = &sandbox.endpoints[0];
    assert_eq!(endpoint.network_name, "app");
    assert_eq!(endpoint.bridge, format!("br-{}", &net[..12]));
    assert_eq!(endpoint.dns_names, ["web", "www", &web[..12]]);
    assert_eq!(endpoint.address.to_string(), "172.18.0.2");
    let client_sandbox = h.net.sandbox(&client).expect("sandbox");
    assert_eq!(client_sandbox.dns_upstream, ["1.1.1.1"]);
    assert_eq!(
        client_sandbox.endpoints[0].address.to_string(),
        "172.18.0.3"
    );
    assert!(
        h.net
            .inner()
            .bridges
            .iter()
            .any(|b| b.bridge == endpoint.bridge && b.masquerade)
    );

    let inspect = h.inspect("web").await;
    let settings = &inspect["NetworkSettings"];
    assert_eq!(
        settings["IPAddress"], "",
        "legacy fields are for the default bridge only"
    );
    assert_eq!(settings["Networks"]["app"]["Aliases"], json!(["www"]));
    assert_eq!(
        settings["Networks"]["app"]["DNSNames"],
        json!(["web", "www", &web[..12]])
    );
    assert_eq!(settings["Networks"]["app"]["NetworkID"], net);
    let (_, network) = h.get("/networks/app").await;
    assert_eq!(
        network["Containers"].as_object().expect("containers").len(),
        2
    );

    let (status, body) = h
        .call(ApiRequest::new(Method::DELETE, "/networks/app"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["message"]
            .as_str()
            .expect("message")
            .contains("active endpoints")
    );
    h.kill("web").await;
    h.kill("client").await;
    let (status, _) = h
        .call(ApiRequest::new(Method::DELETE, "/networks/app"))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(h.net.inner().bridges.len(), 1, "only docker0 is left");
    // A stopped container on a removed network cannot start.
    let (status, body) = h.start("web").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "network app not found");
}

/// Moby's `TestNetHostname` (`docker run --net=weird`): create does not look for the network,
/// start fails with "not found". A 404 from create would make the CLI pull the image again.
#[tokio::test]
async fn an_unknown_network_fails_at_start_not_at_create() {
    let h = harness();
    let (status, created) = h
        .create(
            "app",
            sleep(json!({"HostConfig": {"NetworkMode": "weird"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let inspect = h.inspect("app").await;
    assert_eq!(inspect["HostConfig"]["NetworkMode"], "weird");
    assert_eq!(
        inspect["NetworkSettings"]["Networks"]["weird"]["NetworkID"],
        ""
    );
    let (status, body) = h.start("app").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "network weird not found");
    assert_eq!(h.inspect("app").await["State"]["Status"], "created");

    // Once the network exists, the container joins it by name.
    let id = h.network("weird", json!({})).await;
    let (status, body) = h.start("app").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let inspect = h.inspect("app").await;
    let endpoint = &inspect["NetworkSettings"]["Networks"]["weird"];
    assert_eq!(endpoint["NetworkID"], id.as_str());
    assert_ne!(endpoint["IPAddress"], "");
    let (status, body) = h
        .post("/networks/weird/disconnect", &json!({"Container": "app"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn connect_and_disconnect() {
    let h = harness();
    h.network(
        "n",
        json!({"IPAM": {"Config": [{"Subnet": "10.5.0.0/24"}]}}),
    )
    .await;
    let id = h.run("app", sleep(json!({}))).await;
    let (status, body) = h
        .post(
            "/networks/n/connect",
            &json!({"Container": "app", "EndpointConfig": {
                "Aliases": ["api"], "IPAMConfig": {"IPv4Address": "10.5.0.50"},
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sandbox = h.net.sandbox(&id).expect("sandbox");
    let names: Vec<(&str, String, bool)> = sandbox
        .endpoints
        .iter()
        .map(|e| (e.interface.as_str(), e.address.to_string(), e.default_route))
        .collect();
    assert_eq!(
        names,
        [
            ("eth0", "172.17.0.2".to_owned(), true),
            ("eth1", "10.5.0.50".to_owned(), false)
        ]
    );
    assert!(sandbox.embedded_dns, "on a user network now");
    let inspect = h.inspect("app").await;
    assert_eq!(
        inspect["NetworkSettings"]["Networks"]["n"]["IPAddress"],
        "10.5.0.50"
    );

    let connect_again = h
        .post("/networks/n/connect", &json!({"Container": "app"}))
        .await;
    assert_eq!(connect_again.0, StatusCode::FORBIDDEN);
    let (status, _) = h
        .post("/networks/bridge/disconnect", &json!({"Container": "app"}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let sandbox = h.net.sandbox(&id).expect("sandbox");
    assert_eq!(sandbox.endpoints.len(), 1);
    assert!(sandbox.endpoints[0].default_route, "the gateway moved");
    let not_connected = h
        .post("/networks/bridge/disconnect", &json!({"Container": "app"}))
        .await;
    assert_eq!(not_connected.0, StatusCode::FORBIDDEN);
    let missing = h
        .post("/networks/missing/connect", &json!({"Container": "app"}))
        .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(missing.1["message"], "network missing not found");

    // A stopped container is connected for its next start only.
    h.kill("app").await;
    let (status, _) = h
        .post("/networks/bridge/connect", &json!({"Container": "app"}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(h.net.sandbox(&id).is_none());
    h.start("app").await;
    assert_eq!(h.net.sandbox(&id).expect("sandbox").endpoints.len(), 2);
}

#[tokio::test]
async fn host_and_none_modes() {
    let h = harness();
    let (status, created) = h
        .create(
            "host",
            sleep(json!({"HostConfig": {"NetworkMode": "host", "PublishAllPorts": true}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created["Warnings"],
        json!(["Published ports are discarded when using host network mode"])
    );
    let host = created["Id"].as_str().expect("Id").to_owned();
    let spec = h.runtime.created(&host).expect("created").spec;
    assert!(
        !spec["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .iter()
            .any(|n| n["type"] == "network")
    );
    assert_eq!(spec["linux"]["sysctl"], json!({}));
    h.start("host").await;
    let sandbox = h.net.sandbox(&host).expect("sandbox");
    assert!(sandbox.host_network && sandbox.endpoints.is_empty());
    let connect = h
        .post("/networks/bridge/connect", &json!({"Container": "host"}))
        .await;
    assert_eq!(connect.0, StatusCode::FORBIDDEN);

    let none = h
        .run(
            "none",
            sleep(json!({"HostConfig": {"NetworkMode": "none"}})),
        )
        .await;
    let sandbox = h.net.sandbox(&none).expect("sandbox");
    assert!(!sandbox.host_network && sandbox.endpoints.is_empty());
    assert!(
        h.inspect("none").await["NetworkSettings"]["Networks"]
            .get("none")
            .is_some()
    );
}

#[tokio::test]
async fn container_mode_follows_moby() {
    let h = harness();
    // As in Moby, the container is only looked up at start: a 404 at create would make the CLI
    // pull the image instead.
    let (status, created) = h
        .create(
            "early",
            sleep(json!({"HostConfig": {"NetworkMode": "container:target"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let early = created["Id"].as_str().expect("Id");
    let spec = h.runtime.created(early).expect("created").spec;
    assert!(
        spec["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .contains(&json!({"type": "network"}))
    );
    assert!(!spec.to_string().contains("/containers/target/"));
    let (status, body) = h.start("early").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body["message"],
        "joining network namespace of container: No such container: target"
    );
    let (status, created) = h
        .create(
            "me",
            sleep(json!({"HostConfig": {"NetworkMode": "container:me"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, body) = h.start("me").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "cannot join own network namespace");
    let (_, target) = h.create("target", sleep(json!({}))).await;
    let target = target["Id"].as_str().expect("Id").to_owned();
    let (status, created) = h
        .create(
            "joined",
            sleep(json!({"HostConfig": {"NetworkMode": "container:target"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let joined = created["Id"].as_str().expect("Id").to_owned();
    let spec = h.runtime.created(&joined).expect("created").spec;
    assert!(
        spec["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .contains(&json!({"type": "network", "path": format!("/run/hafen/netns/{target}")}))
    );
    let (status, body) = h.start("joined").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["message"],
        "cannot join network namespace of a non running container: container target is created"
    );
    h.start("target").await;
    let (status, _) = h.start("joined").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // The spec of `early` has no namespace of `target`, which did not exist at its create.
    let (status, body) = h.start("early").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    // Along a chain to the container that owns the namespace (Moby joins its process's).
    let (status, created) = h
        .create(
            "chained",
            sleep(json!({"HostConfig": {"NetworkMode": "container:joined"}})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let chained = created["Id"].as_str().expect("Id").to_owned();
    let spec = h.runtime.created(&chained).expect("created").spec;
    assert!(
        spec["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .contains(&json!({"type": "network", "path": format!("/run/hafen/netns/{target}")}))
    );
    let (status, _) = h.start("chained").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(h.net.sandbox(&joined).is_none(), "no sandbox of its own");
    assert_eq!(
        h.inspect("joined").await["HostsPath"],
        format!("/run/hafen/containers/{target}/hosts")
    );
}

#[tokio::test]
async fn failures_roll_back() {
    let h = harness();
    h.net.inner().taken.push(8080);
    let (_, created) = h
        .create(
            "web",
            sleep(json!({"HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": "8080"}]}}})),
        )
        .await;
    let id = created["Id"].as_str().expect("Id").to_owned();
    let (status, body) = h.start("web").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body["message"]
            .as_str()
            .expect("message")
            .contains("port is already allocated"),
        "{body}"
    );
    assert!(h.net.sandbox(&id).is_none(), "sandbox removed");
    let (_, bridge) = h.get("/networks/bridge").await;
    assert_eq!(bridge["Containers"], json!({}), "address released");
    assert!(!h.runtime.has_task(&id));

    h.net.inner().fail_sandbox = true;
    let (_, created) = h.create("other", sleep(json!({}))).await;
    let other = created["Id"].as_str().expect("Id").to_owned();
    let (status, _) = h.start("other").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!h.runtime.has_task(&other));
    let (_, bridge) = h.get("/networks/bridge").await;
    assert_eq!(bridge["Containers"], json!({}));
    // The process starting fails: the network goes again.
    let (_, created) = h
        .create("missing", json!({"Image": "alpine", "Cmd": ["missing"]}))
        .await;
    let missing = created["Id"].as_str().expect("Id").to_owned();
    let (status, _) = h.start("missing").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.net.sandbox(&missing).is_none());
}

#[tokio::test]
async fn create_validates_networking() {
    let h = harness();
    for (body, status) in [
        (
            sleep(json!({"NetworkingConfig": {"EndpointsConfig": {"bridge": {"Aliases": ["a"]}}}})),
            StatusCode::BAD_REQUEST,
        ),
        (
            sleep(json!({"HostConfig": {"PortBindings": {"80/sctp": [{"HostPort": "80"}]}}})),
            StatusCode::BAD_REQUEST,
        ),
        (
            sleep(json!({"HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": "x"}]}}})),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (got, response) = h.create("", body.clone()).await;
        assert_eq!(got, status, "{body}: {response}");
    }
    // A link must name an existing container (Moby's `registerLinks`).
    let (status, response) = h
        .create("linked", sleep(json!({"HostConfig": {"Links": ["db:db"]}})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response["message"],
        "could not get container for db: No such container: db"
    );
    let (status, _) = h.create("db", sleep(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, created) = h
        .create("linked", sleep(json!({"HostConfig": {"Links": ["db:db"]}})))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        created["Warnings"][0]
            .as_str()
            .expect("warning")
            .starts_with("Links are not supported")
    );
}

#[tokio::test]
async fn network_endpoints() {
    let h = harness();
    let id = h.network("n1", json!({"Labels": {"x": "y"}})).await;
    let (status, body) = h.post("/networks/create", &json!({"Name": "n1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["message"], "network with name n1 already exists");
    let (status, body) = h.get("/networks").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().expect("list").len(), 4);
    let (status, body) = h.get(&format!("/v1.47/networks/{}", &id[..10])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["Name"], "n1");
    assert_eq!(body["Labels"], json!({"x": "y"}));
    let (status, body) = h.get("/networks/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["message"], "network missing not found");
    let (status, _) = h
        .call(ApiRequest::new(Method::DELETE, "/networks/bridge"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    h.network("n2", json!({})).await;
    let (status, body) = h
        .call(ApiRequest::new(Method::POST, "/networks/prune"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"NetworksDeleted": ["n1", "n2"]}));
    let (status, _) = h
        .call(ApiRequest::new(Method::PUT, "/networks/create"))
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = h.post("/networks/n1/connect", &json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no container");
}

/// The typed list of Hafen's own API shows what `GET /containers/json` shows.
#[tokio::test]
async fn typed_container_list_matches_docker_ps() {
    let h = harness();
    let web = h
        .run(
            "web",
            sleep(json!({
                "ExposedPorts": {"443/tcp": {}},
                "HostConfig": {"PortBindings": {
                    "80/tcp": [{"HostPort": "8080"}],
                    "53/udp": [{"HostIp": "127.0.0.1", "HostPort": "5353"}],
                }},
            })),
        )
        .await;
    let (status, created) = h.create("idle", sleep(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let idle = created["Id"].as_str().expect("Id").to_owned();

    let running = h.api.container_summaries(false);
    assert_eq!(running.len(), 1, "{running:?}");
    let summary = &running[0];
    assert_eq!(summary.id, web);
    assert_eq!(summary.name, "web");
    assert_eq!(summary.image, "alpine");
    assert_eq!(summary.state, "running");
    assert!(summary.status.starts_with("Up "), "{}", summary.status);
    let mut ports = summary.ports.clone();
    ports.sort();
    assert_eq!(
        ports,
        [
            "0.0.0.0:8080->80/tcp",
            "127.0.0.1:5353->53/udp",
            "443/tcp",
            "[::]:8080->80/tcp",
        ]
    );

    // Same containers, order, states and texts as Docker's list.
    let (_, list) = h.get("/containers/json?all=1").await;
    let docker: Vec<(String, String, String, String)> = list
        .as_array()
        .expect("list")
        .iter()
        .map(|c| {
            let text = |key: &str| c[key].as_str().expect(key).to_owned();
            (text("Id"), text("Image"), text("State"), text("Status"))
        })
        .collect();
    let all = h.api.container_summaries(true);
    let typed: Vec<(String, String, String, String)> = all
        .iter()
        .map(|s| {
            (
                s.id.clone(),
                s.image.clone(),
                s.state.clone(),
                s.status.clone(),
            )
        })
        .collect();
    assert_eq!(typed, docker);
    let idle = all.iter().find(|s| s.id == idle).expect("idle listed");
    assert_eq!(
        (
            idle.name.as_str(),
            idle.state.as_str(),
            idle.status.as_str()
        ),
        ("idle", "created", "Created")
    );
    assert_eq!(idle.ports, [] as [String; 0]);

    // Stopped: no ports, Docker's exit text.
    h.kill("web").await;
    assert_eq!(h.api.container_summaries(false), []);
    let all = h.api.container_summaries(true);
    let web = all.iter().find(|s| s.name == "web").expect("web listed");
    assert_eq!(web.state, "exited");
    assert!(web.status.starts_with("Exited ("), "{}", web.status);
    assert_eq!(web.ports, [] as [String; 0]);
}

/// Renaming a running container on a user network: the embedded DNS answers to the new name at
/// once (Moby's `UpdateDNSNames`), addresses stay, and network inspect shows the new name. A
/// driver failure leaves everything as it was.
#[tokio::test]
async fn rename_updates_dns_names() {
    let h = harness();
    h.network("app", json!({})).await;
    let web = h
        .run(
            "web",
            sleep(json!({
                "HostConfig": {"NetworkMode": "app"},
                "NetworkingConfig": {"EndpointsConfig": {"app": {"Aliases": ["www"]}}},
            })),
        )
        .await;
    let short = &web[..12];
    let address = h.net.sandbox(&web).expect("sandbox").endpoints[0].address;
    let rename = |name: &str| {
        ApiRequest::new(
            Method::POST,
            &format!("/containers/{web}/rename?name={name}"),
        )
    };

    let (status, body) = h.call(rename("api")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let sandbox = h.net.sandbox(&web).expect("sandbox");
    assert_eq!(sandbox.endpoints[0].dns_names, ["api", "www", short]);
    assert_eq!(sandbox.endpoints[0].address, address);
    let inspect = h.inspect("api").await;
    let app = &inspect["NetworkSettings"]["Networks"]["app"];
    assert_eq!(app["DNSNames"], json!(["api", "www", short]));
    assert_eq!(app["IPAddress"], address.to_string());
    let (_, network) = h.get("/networks/app").await;
    assert_eq!(network["Containers"][&web]["Name"], "api");
    // The typed list of Hafen's own API (gRPC `ContainerService.List`) shows the new name.
    let typed = |name: &str| {
        let all = h.api.container_summaries(true);
        let summary = all.iter().find(|s| s.id == web).expect("listed");
        assert_eq!(summary.name, name);
        summary.state.clone()
    };
    assert_eq!(typed("api"), "running");

    // A free name must not also match a random container ID prefix.
    h.net.inner().fail_sandbox = true;
    let (status, body) = h.call(rename("database")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(h.inspect(&web).await["Name"], "/api");
    assert_eq!(
        h.net.sandbox(&web).expect("sandbox").endpoints[0].dns_names,
        ["api", "www", short]
    );
    let (_, network) = h.get("/networks/app").await;
    assert_eq!(network["Containers"][&web]["Name"], "api");
    let (status, _) = h.get("/containers/database/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the new name is free again");

    // A stopped container gets the new names when it starts again.
    h.kill(&web).await;
    let (status, body) = h.call(rename("database")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(typed("database"), "exited");
    let (status, body) = h.start("database").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        h.net.sandbox(&web).expect("sandbox").endpoints[0].dns_names,
        ["database", "www", short]
    );
}

/// The names `GET /containers/json` lists with `filters` (JSON), sorted.
async fn names(h: &Harness, filters: &str) -> Vec<String> {
    let (status, list) = h.get(&format!("/containers/json?filters={filters}")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut names: Vec<String> = list
        .as_array()
        .expect("list")
        .iter()
        .map(|c| c["Names"][0].as_str().expect("name").to_owned())
        .collect();
    names.sort();
    names
}

/// `docker ps --filter network=…`, `publish=…` and `expose=…`, as Moby's
/// `TestPsListContainersFilterNetwork` and `TestPsListContainersFilterPorts` use them.
#[tokio::test]
async fn the_container_list_filters_by_network_and_ports() {
    let h = harness();
    h.run(
        "random",
        sleep(json!({"ExposedPorts": {"80/tcp": {}},
                     "HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": ""}]}}})),
    )
    .await;
    h.run("exposed", sleep(json!({"ExposedPorts": {"8080/tcp": {}}})))
        .await;
    h.run(
        "fixed",
        sleep(json!({"ExposedPorts": {"90/tcp": {}},
                     "HostConfig": {"PortBindings": {"90/tcp": [{"HostPort": "1090"}]}}})),
    )
    .await;
    h.run(
        "isolated",
        sleep(json!({"HostConfig": {"NetworkMode": "none"}})),
    )
    .await;
    assert_eq!(
        names(&h, r#"{"publish":["80-8080/udp"]}"#).await,
        Vec::<String>::new()
    );
    assert_eq!(
        names(&h, r#"{"expose":["8081"]}"#).await,
        Vec::<String>::new()
    );
    assert_eq!(
        names(&h, r#"{"publish":["80-81"]}"#).await,
        Vec::<String>::new()
    );
    assert_eq!(names(&h, r#"{"expose":["80/tcp"]}"#).await, ["/random"]);
    assert_eq!(names(&h, r#"{"publish":["1090"]}"#).await, ["/fixed"]);
    assert_eq!(names(&h, r#"{"expose":["8080/tcp"]}"#).await, ["/exposed"]);

    assert_eq!(
        names(&h, r#"{"network":["doesnotexist"]}"#).await,
        Vec::<String>::new()
    );
    assert_eq!(
        names(&h, r#"{"network":["bridge"]}"#).await,
        ["/exposed", "/fixed", "/random"]
    );
    assert_eq!(names(&h, r#"{"network":["none"]}"#).await, ["/isolated"]);
    assert_eq!(names(&h, r#"{"network":["bridge","none"]}"#).await.len(), 4);
    let (_, bridge) = h.get("/networks/bridge").await;
    let id = bridge["Id"].as_str().expect("network ID").to_owned();
    let by_prefix = format!(r#"{{"network":["{}"]}}"#, &id[..4]);
    assert_eq!(names(&h, &by_prefix).await.len(), 3);

    let (status, body) = h
        .get(r#"/containers/json?filters={"publish":["1:80"]}"#)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "filter for 'publish' should not contain ':': 1:80"
    );
}

/// Interfaces as `(network, interface)` of a container's sandbox.
fn interfaces(h: &Harness, id: &str) -> Vec<(String, String)> {
    let sandbox = h.net.sandbox(id).expect("sandbox");
    sandbox
        .endpoints
        .iter()
        .map(|e| (e.network_name.clone(), e.interface.clone()))
        .collect()
}

/// `com.docker.network.endpoint.ifname` (Compose's `interface_name`) names the interface in
/// the container, as in Moby's `TestEndpointWithCustomIfname` and Compose's `TestInterfaceName`.
#[tokio::test]
async fn endpoints_name_their_interfaces() {
    let ifname = "com.docker.network.endpoint.ifname";
    let h = harness();
    let id = h
        .run(
            "custom",
            sleep(json!({"NetworkingConfig": {"EndpointsConfig": {
                "bridge": {"DriverOpts": {ifname: "foobar"}},
            }}})),
        )
        .await;
    assert_eq!(interfaces(&h, &id), [("bridge".into(), "foobar".into())]);
    let inspect = h.inspect("custom").await;
    assert_eq!(
        inspect["NetworkSettings"]["Networks"]["bridge"]["DriverOpts"],
        json!({ifname: "foobar"})
    );

    // A generated name never takes a requested one, whatever the order.
    h.network("n", json!({})).await;
    let id = h
        .run(
            "two",
            sleep(json!({
                "HostConfig": {"NetworkMode": "bridge"},
                "NetworkingConfig": {"EndpointsConfig": {
                    "bridge": {},
                    "n": {"DriverOpts": {ifname: "eth0"}},
                }},
            })),
        )
        .await;
    let mut names = interfaces(&h, &id);
    names.sort();
    assert_eq!(
        names,
        [
            ("bridge".into(), "eth1".into()),
            ("n".into(), "eth0".into())
        ]
    );

    // Connected while running: the name must be free in the container.
    h.network("m", json!({})).await;
    let (status, body) = h
        .post(
            "/networks/m/connect",
            &json!({"Container": "two", "EndpointConfig": {"DriverOpts": {ifname: "eth1"}}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "interface name eth1 of network m is already used in the container"
    );
    let (status, body) = h
        .post(
            "/networks/m/connect",
            &json!({"Container": "two", "EndpointConfig": {"DriverOpts": {ifname: "backend"}}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(interfaces(&h, &id).contains(&("m".into(), "backend".into())));

    // Like Moby, create takes any name; the start refuses one Linux does not accept and
    // leaves nothing behind.
    for bad in ["lo", "a/b", "sixteen-chars-xx", "with space"] {
        let (status, created) = h
            .create(
                "bad",
                sleep(json!({"NetworkingConfig": {"EndpointsConfig": {
                    "bridge": {"DriverOpts": {ifname: bad}},
                }}})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let bad_id = created["Id"].as_str().expect("Id").to_owned();
        let (status, body) = h.start("bad").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert!(
            body["message"]
                .as_str()
                .expect("message")
                .starts_with(&format!("invalid interface name {bad:?}")),
            "{body}"
        );
        assert!(h.net.sandbox(&bad_id).is_none());
        assert!(!h.runtime.has_task(&bad_id));
        let (status, _) = h
            .call(ApiRequest::new(Method::DELETE, "/containers/bad"))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (_, bridge) = h.get("/networks/bridge").await;
    assert_eq!(
        bridge["Containers"].as_object().expect("Containers").len(),
        2,
        "only custom and two hold addresses: {bridge}"
    );
}
