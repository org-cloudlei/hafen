//! What the guest's network steps of a container start cost in a real kernel (Linux only):
//!
//! - re-applying the bridge networks' forwarding rules (the table `ip hafen_net` replaced by one
//!   nfnetlink batch), as `hafen-init` did before every container start until it skipped
//!   unchanged rules (`Networking::configure_networks`), against the unchanged request now;
//! - a default-bridge sandbox through [`Networking`] on [`LinuxNet`]: `ConfigureSandbox`
//!   (namespace, veth pair, address, route, files) at the start and `RemoveSandbox` at the
//!   exit.
//!
//! A measurement, not a check: `#[ignore]`d, run it explicitly and read the printed
//! percentiles:
//!
//! ```sh
//! cargo test -p hafen-init --release --test network_cost -- --ignored --nocapture
//! ```
//!
//! It re-runs itself in a fresh user, network and mount namespace (`unshare --user
//! --map-root-user --net --mount`, with a tmpfs on `/run`), as `tests/nftables.rs` does: nothing
//! outside these namespaces changes. The numbers are the host kernel's, not the guest's; see
//! `bench/start-latency.md`.
#![cfg(target_os = "linux")]

use std::env;
use std::net::Ipv4Addr;
use std::process::Command;
use std::time::{Duration, Instant};

use hafen_guest_api::v1;
use hafen_init::bridge::{Bridge, Endpoint, Ipv4Net, NetSystem as _, Networking, host_veth_name};
use hafen_init::netdev::LinuxNet;
use hafen_init::netlink::apply_batch;
use hafen_init::nftables;
use nix::mount::{MsFlags, mount};

/// Set in the child that runs inside the namespace.
const CHILD_ENV: &str = "HAFEN_NETWORK_COST_NETNS";

/// Measured repetitions after a few unmeasured ones.
const ITERATIONS: usize = 300;
const WARMUP: usize = 20;

/// Sandboxes created and removed.
const SANDBOXES: usize = 200;

#[test]
#[ignore = "measurement; run with --ignored --nocapture"]
fn network_costs() {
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
    assert!(
        output.status.success(),
        "child failed\n--- stdout\n{stdout}\n--- stderr\n{stderr}"
    );
    for line in stdout.lines().filter(|line| line.starts_with("cost:")) {
        println!("{line}");
    }
}

/// Runs only inside the namespace created by [`network_costs`].
#[test]
#[ignore = "runs inside a network namespace, started by network_costs"]
fn in_namespace() {
    if env::var_os(CHILD_ENV).is_none() {
        eprintln!("skipped: only runs inside the measurement's own network namespace");
        return;
    }
    rules();
    // The netns and container file directories live under /run: a tmpfs of this namespace.
    mount(
        Some("tmpfs"),
        "/run",
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .expect("tmpfs on /run");
    sandboxes();
    removal_steps();
}

/// The forwarding rules replaced, as before every container start until they were skipped.
fn rules() {
    for count in [1, 4] {
        let bridges = bridges(count);
        let mut seq = 1_u32;
        let samples = measure(WARMUP, ITERATIONS, || {
            let (batch, last) = nftables::networks_batch(&bridges, seq);
            seq = last.wrapping_add(2);
            let began = Instant::now();
            apply_batch(&batch, last).expect("apply");
            began.elapsed()
        });
        report(&format!("rules applied, {count} bridge(s)"), samples);
    }
}

/// Through [`Networking`]: the unchanged `ConfigureNetworks` of every start, then a
/// default-bridge sandbox created and removed.
fn sandboxes() {
    let mut net = Networking::new(LinuxNet::new());
    let wire = vec![v1::BridgeNetwork {
        bridge: "docker0".to_owned(),
        subnet: "172.17.0.0/16".to_owned(),
        gateway: "172.17.0.1".to_owned(),
        internal: false,
        masquerade: true,
        mtu: 1500,
    }];
    net.configure_networks(&wire).expect("networks");
    let samples = measure(WARMUP, ITERATIONS, || {
        let began = Instant::now();
        net.configure_networks(&wire).expect("unchanged networks");
        began.elapsed()
    });
    report("ConfigureNetworks, unchanged (now skipped)", samples);

    let mut configure = Vec::new();
    let mut remove = Vec::new();
    for n in 0..WARMUP + SANDBOXES {
        let id = format!("{n:064x}");
        let sandbox = v1::Sandbox {
            id: id.clone(),
            host_network: false,
            endpoints: vec![v1::Endpoint {
                bridge: "docker0".to_owned(),
                interface: "eth0".to_owned(),
                mac_address: "02:42:ac:11:00:02".to_owned(),
                address: "172.17.0.2/16".to_owned(),
                default_route: true,
                network_name: "bridge".to_owned(),
                dns_names: Vec::new(),
            }],
            hostname: format!("{}\n", &id[..12]),
            hosts: "127.0.0.1\tlocalhost\n".to_owned(),
            resolv_conf: "nameserver 192.168.64.1\n".to_owned(),
            embedded_dns: false,
            dns_upstream: Vec::new(),
        };
        let began = Instant::now();
        net.configure_sandbox(&sandbox).expect("sandbox");
        let configured = began.elapsed();
        let began = Instant::now();
        net.remove_sandbox(&id).expect("remove");
        let removed = began.elapsed();
        if n >= WARMUP {
            configure.push(configured);
            remove.push(removed);
        }
    }
    report("ConfigureSandbox, default bridge", configure);
    report("RemoveSandbox, default bridge", remove);
}

/// The steps of `RemoveSandbox`: deleting the veth pair, then the namespace.
fn removal_steps() {
    let mut system = LinuxNet::new();
    let docker0 = bridges(1).remove(0);
    let endpoint = Endpoint {
        bridge: "docker0".to_owned(),
        interface: "eth0".to_owned(),
        mac: [2, 0x42, 0xac, 0x11, 0, 2],
        address: Ipv4Addr::new(172, 17, 0, 2),
        prefix: 16,
        default_route: true,
        network_name: "bridge".to_owned(),
        dns_names: Vec::new(),
    };
    let mut veth = Vec::new();
    let mut namespace = Vec::new();
    for n in 0..WARMUP + SANDBOXES {
        let id = format!("{:064x}", n + 1_000_000);
        let host_veth = host_veth_name(&id, "eth0");
        system.create_namespace(&id).expect("namespace");
        system
            .add_endpoint(&id, &host_veth, &endpoint, &docker0)
            .expect("endpoint");
        let began = Instant::now();
        system.remove_endpoint(&host_veth).expect("remove endpoint");
        let removed = began.elapsed();
        let began = Instant::now();
        system.delete_namespace(&id).expect("delete namespace");
        let deleted = began.elapsed();
        if n >= WARMUP {
            veth.push(removed);
            namespace.push(deleted);
        }
    }
    report("RemoveSandbox step: delete the veth pair", veth);
    report("RemoveSandbox step: delete the namespace", namespace);
}

fn bridges(count: u8) -> Vec<Bridge> {
    (0..count)
        .map(|i| {
            let subnet = Ipv4Addr::new(172, 17 + i, 0, 0);
            Bridge {
                name: if i == 0 {
                    "docker0".to_owned()
                } else {
                    format!("br-{i:012}")
                },
                subnet: Ipv4Net::new(subnet, 16).expect("subnet"),
                gateway: Ipv4Addr::new(172, 17 + i, 0, 1),
                internal: false,
                masquerade: true,
                mtu: 1500,
            }
        })
        .collect()
}

fn measure(warmup: usize, iterations: usize, mut run: impl FnMut() -> Duration) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for round in 0..warmup + iterations {
        let elapsed = run();
        if round >= warmup {
            samples.push(elapsed);
        }
    }
    samples
}

fn report(what: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let at = |q: f64| {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index into a short list"
        )]
        let index = ((samples.len() - 1) as f64 * q).round() as usize;
        samples[index]
    };
    let micros = |d: Duration| d.as_secs_f64() * 1e6;
    println!(
        "cost: {what}: n={}, p50 {:.1} µs, p99 {:.1} µs, max {:.1} µs",
        samples.len(),
        micros(at(0.5)),
        micros(at(0.99)),
        micros(*samples.last().expect("samples")),
    );
}
