//! Published ports as the guest's own network namespace sees them (`docker run --network host`),
//! on a real kernel (Linux only).
//!
//! Regression test for Moby's `TestDockerCLIPortSuite/TestPortHostBinding`,
//! `TestPortExposeHostBinding` and `TestPortBindingOnSandbox`: a container on the host network
//! connects to `127.0.0.1:<published port>` (or `localhost`), which only the `output` chain of
//! the ports table translates, and only with the loopback hairpin of the networks table
//! (masquerade, `route_localnet`). The test drives the guest's real code paths:
//! [`Networking`] with [`LinuxNet`] builds bridges and a container's namespace, and
//! [`PortForwarding`] with [`NftFirewall`] publishes the ports.
//!
//! It needs `CAP_NET_ADMIN` and a private `/run`, so it re-runs itself inside fresh user,
//! network and mount namespaces (`unshare --user --map-root-user --net --mount`): nothing outside
//! them changes. Where unprivileged user namespaces, `NETLINK_NETFILTER` or the `ip` tool are not
//! available, it is skipped with a message.
#![cfg(target_os = "linux")]

use std::env;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use hafen_guest_api::v1;
use hafen_init::bridge::Networking;
use hafen_init::netdev::LinuxNet;
use hafen_init::netlink::{NftFirewall, apply_batch};
use hafen_init::nftables;
use hafen_init::ports::{PortForwarding, Protocol, Request};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, setns};

/// Set in the child that runs inside the namespaces.
const CHILD_ENV: &str = "HAFEN_HOST_NETWORK_TEST_NETNS";

/// `EPROTONOSUPPORT`, as in `tests/nftables.rs`.
const EPROTONOSUPPORT: i32 = 93;

/// The container's ID (the guest only accepts Docker's 64 hex digits).
const ID: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";

/// A normal network and an internal one, as in `TestPortBindingOnSandbox`.
const FOO: &str = "br-foo";
const INTERNAL: &str = "br-int";
const FOO_GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 30, 0, 1);
const FOO_ADDRESS: Ipv4Addr = Ipv4Addr::new(172, 30, 0, 2);

/// How long a connection attempt may take; a dropped SYN ends with this timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

#[test]
fn published_ports_are_reachable_from_the_guests_own_namespace() {
    let exe = env::current_exe().expect("test binary");
    let output = match Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--mount", "--"])
        .arg(exe)
        .args([
            "--exact",
            "in_namespace",
            "--include-ignored",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("skipped: cannot run unshare: {error}");
            return;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() && stderr.starts_with("unshare:") {
        eprintln!("skipped: no unprivileged user namespaces here: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "child failed\n--- stdout\n{stdout}\n--- stderr\n{stderr}"
    );
    for line in stderr.lines().filter(|line| line.starts_with("skipped:")) {
        eprintln!("{line}");
    }
    assert!(
        stdout.contains("1 passed"),
        "child did not run the test\n{stdout}"
    );
}

/// Runs only inside the namespaces created by
/// [`published_ports_are_reachable_from_the_guests_own_namespace`].
#[test]
#[ignore = "runs inside private namespaces, started by \
            published_ports_are_reachable_from_the_guests_own_namespace"]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario, step by step like the Moby tests it covers"
)]
fn in_namespace() {
    if env::var_os(CHILD_ENV).is_none() {
        eprintln!("skipped: only runs inside the test's own namespaces");
        return;
    }
    let (probe, last) = nftables::batch(&[], 1);
    if let Err(error) = apply_batch(&probe, last)
        && error.raw_os_error() == Some(EPROTONOSUPPORT)
    {
        eprintln!("skipped: no NETLINK_NETFILTER sockets here (emulator?): {error}");
        return;
    }
    if !ip(&["link", "set", "lo", "up"]) {
        eprintln!("skipped: the ip tool is missing");
        return;
    }
    // Namespaces and container files live under /run/hafen: a private, empty /run.
    mount(
        Some("tmpfs"),
        "/run",
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .expect("tmpfs on /run");

    let mut net = Networking::new(LinuxNet::new());
    net.configure_networks(&[
        network(FOO, "172.30.0.0/24", false),
        network(INTERNAL, "172.31.0.0/24", true),
    ])
    .expect("networks");
    // The hairpin is only open on the network that can have published ports.
    assert_eq!(route_localnet(FOO), "1");
    assert_eq!(route_localnet(INTERNAL), "0");
    check_listing(
        &["ip", nftables::NETWORK_TABLE],
        &nftables::render_networks(&[
            bridge(FOO, "172.30.0.0/24", false),
            bridge(INTERNAL, "172.31.0.0/24", true),
        ]),
    );

    // `docker run --net internal-net -p 8080:8080`: the host publishes nothing on an internal
    // network, so the port is closed.
    let netns = net
        .configure_sandbox(&sandbox(vec![endpoint(
            INTERNAL,
            "eth0",
            "172.31.0.2/24",
            false,
        )]))
        .expect("sandbox")
        .expect("own namespace");
    serve(&netns, 8080);
    serve(&netns, 80);
    let loopback = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    assert_refused(loopback(8080));

    // `docker network connect foo-net c1`: the ports now forward to the new address.
    net.configure_sandbox(&sandbox(vec![
        endpoint(INTERNAL, "eth0", "172.31.0.2/24", false),
        endpoint(FOO, "eth1", "172.30.0.2/24", true),
    ]))
    .expect("connect");
    let mut ports = PortForwarding::new(NftFirewall::new());
    let fixed = ports
        .add(vec![request(Some(8080), 8080)])
        .expect("fixed port");
    assert_eq!(fixed[0].published_port, 8080);
    check_listing(&["inet", nftables::TABLE], &nftables::render(&ports.list()));
    // `nc localhost 8080` and `nc 127.0.0.1 8080` from the host network.
    assert_eq!(fetch(loopback(8080)).expect("127.0.0.1:8080"), "hello 8080");
    let localhost = ("localhost", 8080)
        .to_socket_addrs_v4()
        .expect("localhost resolves to 127.0.0.1");
    assert_eq!(fetch(localhost).expect("localhost:8080"), "hello 8080");
    // Another local address of the guest (the bridge's gateway) works too.
    assert_eq!(
        fetch(SocketAddr::from((FOO_GATEWAY, 8080))).expect("gateway"),
        "hello 8080"
    );

    // `-P --expose 80`: a dynamic port from the ephemeral range.
    let dynamic = ports
        .add(vec![request(None, 80)])
        .expect("dynamic port")
        .remove(0)
        .published_port;
    assert!(
        nftables_ports().contains(&dynamic),
        "{dynamic} in the ruleset"
    );
    assert_eq!(fetch(loopback(dynamic)).expect("dynamic"), "hello 80");

    // The guard: with `route_localnet` on, a container must still not reach the guest's own
    // loopback services, even if it routes 127.0.0.0/8 to its gateway.
    let secret = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback service");
    let secret_port = secret.local_addr().expect("address").port();
    thread::spawn(move || {
        for mut stream in secret.incoming().flatten() {
            let _ = stream.write_all(b"secret");
        }
    });
    assert_eq!(fetch(loopback(secret_port)).expect("own service"), "secret");
    route_loopback_to_gateway(&netns);
    let attack = in_netns(&netns, move || fetch(loopback(secret_port)));
    assert!(attack.is_err(), "guarded: {attack:?}");
    // Control: without the guard the same packets do reach the service, so the check above
    // proves that the guard (not something else) stops them.
    if Command::new("nft")
        .args([
            "flush",
            "chain",
            "ip",
            nftables::NETWORK_TABLE,
            "prerouting",
        ])
        .status()
        .is_ok_and(|status| status.success())
    {
        let unguarded = in_netns(&netns, move || fetch(loopback(secret_port)));
        assert_eq!(unguarded.expect("without the guard"), "secret");
        // Put the guard back as the guest applies it.
        let (batch, last) = nftables::networks_batch(
            &[
                bridge(FOO, "172.30.0.0/24", false),
                bridge(INTERNAL, "172.31.0.0/24", true),
            ],
            1000,
        );
        apply_batch(&batch, last).expect("restore the network rules");
        let attack = in_netns(&netns, move || fetch(loopback(secret_port)));
        assert!(attack.is_err(), "guarded again: {attack:?}");
    } else {
        eprintln!("not checked: cannot run nft to remove the guard");
    }

    // `docker rm -f`: the ports are released and closed again.
    let removed = ports.remove(&[], "c1").expect("unpublish");
    assert_eq!(removed.len(), 2);
    assert_refused(loopback(8080));
    assert_refused(loopback(dynamic));
    assert!(nftables_ports().is_empty(), "no rules left");
    net.remove_sandbox(ID).expect("remove sandbox");
    assert!(!fs::exists(&netns).expect("stat"), "namespace removed");
    net.configure_networks(&[]).expect("no networks");
    assert!(!fs::exists(format!("/sys/class/net/{FOO}")).expect("stat"));
    check_listing(
        &["ip", nftables::NETWORK_TABLE],
        &nftables::render_networks(&[]),
    );
}

fn network(name: &str, subnet: &str, internal: bool) -> v1::BridgeNetwork {
    let gateway = bridge(name, subnet, internal).gateway;
    v1::BridgeNetwork {
        bridge: name.into(),
        subnet: subnet.into(),
        gateway: gateway.to_string(),
        internal,
        masquerade: true,
        mtu: 0,
    }
}

fn bridge(name: &str, subnet: &str, internal: bool) -> hafen_init::bridge::Bridge {
    let (address, prefix) = hafen_init::bridge::parse_cidr(subnet).expect("subnet");
    let subnet = hafen_init::bridge::Ipv4Net::new(address, prefix).expect("net");
    hafen_init::bridge::Bridge {
        name: name.into(),
        subnet,
        gateway: Ipv4Addr::from_bits(subnet.address.to_bits() + 1),
        internal,
        masquerade: true,
        mtu: 1500,
    }
}

fn endpoint(bridge: &str, interface: &str, address: &str, route: bool) -> v1::Endpoint {
    v1::Endpoint {
        bridge: bridge.into(),
        interface: interface.into(),
        mac_address: if interface == "eth0" {
            "02:42:ac:1f:00:02".into()
        } else {
            "02:42:ac:1e:00:02".into()
        },
        address: address.into(),
        default_route: route,
        network_name: bridge.into(),
        dns_names: Vec::new(),
    }
}

fn sandbox(endpoints: Vec<v1::Endpoint>) -> v1::Sandbox {
    v1::Sandbox {
        id: ID.into(),
        host_network: false,
        endpoints,
        hostname: "c1\n".into(),
        hosts: "127.0.0.1\tlocalhost\n".into(),
        resolv_conf: String::new(),
        embedded_dns: false,
        dns_upstream: Vec::new(),
    }
}

/// `-p <published>:<target>/tcp` (or `-P` without `published`) to the container on `br-foo`.
fn request(published: Option<u16>, target: u16) -> Request {
    Request {
        protocol: Protocol::Tcp,
        published_port: published,
        target_address: FOO_ADDRESS.into(),
        target_port: target,
        owner: "c1".into(),
    }
}

/// Runs `ip` with `args`; false if the tool is missing.
fn ip(args: &[&str]) -> bool {
    match Command::new("ip").args(args).status() {
        Ok(status) => {
            assert!(status.success(), "ip {args:?} failed");
            true
        }
        Err(_) => false,
    }
}

fn route_localnet(interface: &str) -> String {
    fs::read_to_string(format!(
        "/proc/sys/net/ipv4/conf/{interface}/route_localnet"
    ))
    .expect("sysctl")
    .trim()
    .to_owned()
}

/// Runs `work` on a thread inside the network namespace at `path`.
fn in_netns<T: Send + 'static>(path: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let namespace = File::open(path).expect("namespace");
    thread::spawn(move || {
        setns(namespace, CloneFlags::CLONE_NEWNET).expect("setns");
        work()
    })
    .join()
    .expect("namespace thread")
}

/// A server in the container's namespace that answers every connection with `hello <port>`.
fn serve(netns: &str, port: u16) {
    let namespace = File::open(netns).expect("namespace");
    let (ready, bound) = mpsc::channel();
    thread::spawn(move || {
        setns(namespace, CloneFlags::CLONE_NEWNET).expect("setns");
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).expect("bind");
        ready.send(()).expect("ready");
        for mut stream in listener.incoming().flatten() {
            let _ = stream.write_all(format!("hello {port}").as_bytes());
        }
    });
    bound.recv().expect("server ready");
}

/// What the server at `address` says.
fn fetch(address: SocketAddr) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

fn assert_refused(address: SocketAddr) {
    let error = fetch(address).expect_err("closed port");
    assert_eq!(
        error.kind(),
        io::ErrorKind::ConnectionRefused,
        "{address}: {error}"
    );
}

/// Inside the container: sends 127.0.0.0/8 to the gateway instead of its own `lo`, as a
/// container with `CAP_NET_ADMIN` could.
fn route_loopback_to_gateway(netns: &str) {
    in_netns(netns, || {
        for interface in ["all", "eth1"] {
            fs::write(
                format!("/proc/sys/net/ipv4/conf/{interface}/route_localnet"),
                "1",
            )
            .expect("route_localnet in the container");
        }
        assert!(ip(&[
            "route",
            "del",
            "table",
            "local",
            "127.0.0.0/8",
            "dev",
            "lo"
        ]));
        assert!(ip(&[
            "route",
            "del",
            "table",
            "local",
            "127.0.0.1",
            "dev",
            "lo"
        ]));
        let gateway = FOO_GATEWAY.to_string();
        assert!(ip(&[
            "route",
            "add",
            "127.0.0.0/8",
            "via",
            &gateway,
            "dev",
            "eth1",
            "onlink"
        ]));
    });
}

/// The published ports in the ruleset's output chain, from `nft`.
fn nftables_ports() -> Vec<u16> {
    let Ok(output) = Command::new("nft")
        .args(["list", "chain", "inet", nftables::TABLE, "output"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[0] == "dport")
        .filter_map(|pair| pair[1].parse().ok())
        .collect()
}

/// Compares `nft list table <family> <name>` with `expected`, if `nft` is installed.
fn check_listing(table: &[&str; 2], expected: &str) {
    let output = match Command::new("nft")
        .arg("list")
        .arg("table")
        .args(table)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("not compared: cannot run nft: {error}");
            return;
        }
    };
    assert!(
        output.status.success(),
        "nft list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).expect("utf-8"), expected);
}

/// The first IPv4 address a host name resolves to, as busybox `nc` picks it.
trait ToSocketAddrV4 {
    fn to_socket_addrs_v4(self) -> Option<SocketAddr>;
}

impl ToSocketAddrV4 for (&str, u16) {
    fn to_socket_addrs_v4(self) -> Option<SocketAddr> {
        std::net::ToSocketAddrs::to_socket_addrs(&self)
            .ok()?
            .find(SocketAddr::is_ipv4)
    }
}
