use serde_json::json;

use super::*;
use crate::query::Query;

fn create(networks: &Networks, body: Value) -> Result<String, Error> {
    networks.create(serde_json::from_value(body).expect("valid body"))
}

fn filters(query: &str) -> Filters {
    Query::parse(Some(query)).filters().expect("filters")
}

const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const C2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";

#[test]
fn predefined_networks_like_docker() {
    let networks = Networks::new();
    let bridge = networks.inspect("bridge").expect("bridge");
    assert_eq!(bridge["Options"][OPT_MTU], "65535");
    assert_eq!(bridge["Driver"], "bridge");
    assert_eq!(
        bridge["IPAM"]["Config"],
        json!([{"Subnet": "172.17.0.0/16", "Gateway": "172.17.0.1"}])
    );
    assert_eq!(
        bridge["Options"]["com.docker.network.bridge.name"],
        "docker0"
    );
    assert_eq!(networks.inspect("host").expect("host")["Driver"], "host");
    assert_eq!(networks.inspect("none").expect("none")["Driver"], "null");
    let listed = networks.list(&Filters::default()).expect("list");
    assert_eq!(listed.len(), 3);
    assert_eq!(
        networks.bridges(),
        [BridgeSpec {
            bridge: "docker0".to_owned(),
            subnet: ipam::DEFAULT_BRIDGE_SUBNET,
            gateway: Ipv4Addr::new(172, 17, 0, 1),
            internal: false,
            masquerade: true,
            mtu: 65_535,
        }]
    );
    for name in PREDEFINED {
        assert!(matches!(networks.remove(name), Err(Error::Forbidden(_))));
    }
}

#[test]
fn creates_networks_from_the_default_pools() {
    let networks = Networks::new();
    let id = create(&networks, json!({"Name": "n1", "Labels": {"a": "1"}})).expect("created");
    let n1 = networks.get("n1").expect("by name");
    assert_eq!(n1.id, id);
    assert_eq!(n1.mtu, 65_535);
    assert_eq!(networks.get(&id[..6]).expect("by prefix").name, "n1");
    assert_eq!(n1.bridge, format!("br-{}", &id[..12]));
    let view = networks.inspect("n1").expect("inspect");
    assert_eq!(
        view["IPAM"]["Config"],
        json!([{"Subnet": "172.18.0.0/16", "Gateway": "172.18.0.1"}])
    );
    assert_eq!(view["Labels"], json!({"a": "1"}));
    assert_eq!(view["Containers"], json!({}));
    assert_eq!(view["Scope"], "local");

    create(&networks, json!({"Name": "n2", "Internal": true})).expect("created");
    let n2 = networks.get("n2").expect("n2");
    assert_eq!(
        n2.ipam.as_ref().map(|i| i.subnet.to_string()).as_deref(),
        Some("172.19.0.0/16")
    );
    let spec = networks
        .bridges()
        .into_iter()
        .find(|b| b.bridge == n2.bridge)
        .expect("bridge");
    assert!(spec.internal && !spec.masquerade);

    // A removed network's subnet is free again.
    networks.remove("n1").expect("removed");
    create(&networks, json!({"Name": "n3"})).expect("created");
    assert_eq!(
        networks
            .get("n3")
            .expect("n3")
            .ipam
            .map(|i| i.subnet.to_string())
            .as_deref(),
        Some("172.18.0.0/16")
    );
}

#[test]
fn skips_the_uplink_subnet() {
    let networks = Networks::new();
    networks.avoid("172.20.0.0/24".parse().expect("net"));
    for name in ["a", "b", "c"] {
        create(&networks, json!({"Name": name})).expect("created");
    }
    let subnet = networks
        .get("c")
        .expect("c")
        .ipam
        .map(|i| i.subnet.to_string());
    assert_eq!(subnet.as_deref(), Some("172.21.0.0/16"));
}

#[test]
fn user_subnets_and_options() {
    let networks = Networks::new();
    create(
        &networks,
        json!({
            "Name": "custom",
            "IPAM": {"Driver": "default", "Config": [{
                "Subnet": "10.10.0.0/24", "Gateway": "10.10.0.254", "IPRange": "10.10.0.128/25",
            }]},
            "Options": {
                "com.docker.network.bridge.name": "hafen-custom",
                "com.docker.network.driver.mtu": "9000",
            },
        }),
    )
    .expect("created");
    let network = networks.get("custom").expect("custom");
    assert!(network.user_subnet);
    assert_eq!(network.bridge, "hafen-custom");
    assert_eq!(network.mtu, 9000);
    let endpoint = networks
        .allocate(&network.id, C1, "/web", None, None)
        .expect("endpoint");
    assert_eq!(endpoint.address, Ipv4Addr::new(10, 10, 0, 128));
    assert_eq!(endpoint.gateway, Ipv4Addr::new(10, 10, 0, 254));
    assert_eq!(endpoint.prefix, 24);
    assert_eq!(endpoint.mac_address, "02:42:0a:0a:00:80");
    assert_eq!(endpoint.container_name, "web");

    // Overlapping subnets are refused.
    let overlap = create(
        &networks,
        json!({"Name": "x", "IPAM": {"Config": [{"Subnet": "10.10.0.0/16"}]}}),
    );
    assert!(matches!(overlap, Err(Error::Forbidden(_))), "{overlap:?}");
}

#[test]
fn rejects_what_docker_or_hafen_rejects() {
    let networks = Networks::new();
    create(&networks, json!({"Name": "n"})).expect("created");
    let check = |body: Value| create(&networks, body).expect_err("rejected");
    assert!(matches!(check(json!({"Name": "n"})), Error::Conflict(_)));
    assert!(matches!(
        check(json!({"Name": "bridge"})),
        Error::Forbidden(_)
    ));
    assert!(matches!(
        check(json!({"Name": "x", "Driver": "host"})),
        Error::Forbidden(_)
    ));
    for body in [
        json!({"Name": ""}),
        json!({"Name": "x y"}),
        json!({"Name": "x", "Driver": "overlay"}),
        json!({"Name": "x", "EnableIPv6": true}),
        json!({"Name": "x", "IPAM": {"Driver": "custom"}}),
        json!({"Name": "x", "IPAM": {"Config": [{"Subnet": "fd00::/64"}]}}),
        json!({"Name": "x", "IPAM": {"Config": [{"Subnet": "10.0.0.1/24"}]}}),
        json!({"Name": "x", "IPAM": {"Config": [{"Subnet": "10.0.0.0/24", "Gateway": "10.0.1.1"}]}}),
        json!({"Name": "x", "Options": {"com.docker.network.driver.mtu": "10"}}),
        json!({"Name": "x", "Options": {"com.docker.network.bridge.name": "much-too-long-name"}}),
        json!({"Name": "x", "Ingress": true}),
    ] {
        assert!(
            matches!(
                create(&networks, body.clone()),
                Err(Error::InvalidParameter(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn endpoints_block_removal_and_show_in_inspect() {
    let networks = Networks::new();
    let id = create(&networks, json!({"Name": "n"})).expect("created");
    let a = networks.allocate(&id, C1, "/a", None, None).expect("a");
    let b = networks.allocate(&id, C2, "/b", None, None).expect("b");
    assert_eq!(a.address, Ipv4Addr::new(172, 18, 0, 2));
    assert_eq!(b.address, Ipv4Addr::new(172, 18, 0, 3));
    assert!(matches!(
        networks.allocate(&id, C1, "/a", None, None),
        Err(Error::Forbidden(_))
    ));
    let view = networks.inspect("n").expect("inspect");
    assert_eq!(view["Containers"][C1]["IPv4Address"], "172.18.0.2/16");
    assert_eq!(view["Containers"][C1]["Name"], "a");
    assert_eq!(view["Containers"][C2]["EndpointID"], b.id);
    let removed = networks.remove("n");
    assert!(
        matches!(&removed, Err(Error::Forbidden(m)) if m.contains("has active endpoints")),
        "{removed:?}"
    );
    networks.release(&id, C1);
    networks.release(&id, C2);
    networks.release(&id, C2);
    networks.remove("n").expect("removed");
    assert!(matches!(networks.get("n"), Err(Error::NoSuchNetwork(_))));
}

#[test]
fn requested_addresses_need_a_user_subnet() {
    let networks = Networks::new();
    let auto = create(&networks, json!({"Name": "auto"})).expect("created");
    let fixed = create(
        &networks,
        json!({"Name": "fixed", "IPAM": {"Config": [{"Subnet": "10.1.0.0/16"}]}}),
    )
    .expect("created");
    let ip = Ipv4Addr::new(10, 1, 2, 3);
    assert!(matches!(
        networks.allocate(&auto, C1, "/a", Some(Ipv4Addr::new(172, 18, 0, 9)), None),
        Err(Error::InvalidParameter(_))
    ));
    let endpoint = networks
        .allocate(&fixed, C1, "/a", Some(ip), Some("02:00:00:00:00:01"))
        .expect("fixed");
    assert_eq!(endpoint.address, ip);
    assert_eq!(endpoint.mac_address, "02:00:00:00:00:01");
    assert!(
        networks.allocate(&fixed, C2, "/b", Some(ip), None).is_err(),
        "taken"
    );
}

#[test]
fn list_filters_and_prune() {
    let networks = Networks::new();
    let id = create(
        &networks,
        json!({"Name": "web-net", "Labels": {"team": "a"}}),
    )
    .expect("created");
    create(&networks, json!({"Name": "db-net"})).expect("created");
    let names = |query: &str| -> Vec<String> {
        networks
            .list(&filters(query))
            .expect("list")
            .iter()
            .map(|n| n["Name"].as_str().expect("name").to_owned())
            .collect()
    };
    assert_eq!(names(r#"filters={"name":["web"]}"#), ["web-net"]);
    assert_eq!(
        names(r#"filters={"type":["custom"]}"#),
        ["web-net", "db-net"]
    );
    assert_eq!(
        names(r#"filters={"type":["builtin"]}"#),
        ["bridge", "host", "none"]
    );
    assert_eq!(names(r#"filters={"driver":["null"]}"#), ["none"]);
    assert_eq!(names(r#"filters={"label":["team=a"]}"#), ["web-net"]);
    assert_eq!(
        names(&format!(r#"filters={{"id":["{}"]}}"#, &id[..8])),
        ["web-net"]
    );
    assert!(
        networks
            .list(&filters(r#"filters={"bogus":["x"]}"#))
            .is_err()
    );
    assert!(
        networks
            .list(&filters(r#"filters={"type":["x"]}"#))
            .is_err()
    );

    networks
        .allocate(&id, C1, "/a", None, None)
        .expect("endpoint");
    assert_eq!(names(r#"filters={"dangling":["true"]}"#), ["db-net"]);
    assert_eq!(
        networks.prune(&Filters::default()).expect("prune"),
        ["db-net"]
    );
    assert_eq!(names(""), ["bridge", "host", "none", "web-net"]);
}
