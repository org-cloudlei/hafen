//! Applies the published-port ruleset to a real kernel (Linux only).
//!
//! The test needs `CAP_NET_ADMIN`, so it re-runs itself inside a fresh user and network
//! namespace (`unshare --user --map-root-user --net`): nothing outside that namespace changes.
//! Where unprivileged user namespaces are not allowed (some CI runners), it is skipped with a
//! message. If `nft` is installed, the loaded ruleset is also compared with
//! [`nftables::render`].
#![cfg(target_os = "linux")]

use std::env;
use std::net::IpAddr;
use std::process::Command;

use hafen_init::netlink::{NftFirewall, apply_batch};
use hafen_init::nftables;
use hafen_init::ports::{Firewall, Mapping, Protocol};

/// Set in the child that runs inside the namespace.
const CHILD_ENV: &str = "HAFEN_NFTABLES_TEST_NETNS";

/// `EPROTONOSUPPORT` (the same number on every Linux architecture Hafen targets). User-mode
/// emulators such as qemu-user only translate a few netlink protocols and return it for
/// `NETLINK_NETFILTER`.
const EPROTONOSUPPORT: i32 = 93;

fn mapping(protocol: Protocol, port: u16, target: &str, target_port: u16) -> Mapping {
    Mapping {
        protocol,
        published_port: port,
        target_address: target.parse::<IpAddr>().expect("address"),
        target_port,
        owner: "c1".to_owned(),
    }
}

#[test]
fn ruleset_loads_into_the_kernel() {
    let exe = env::current_exe().expect("test binary");
    let output = match Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--"])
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

/// Runs only inside the namespace created by [`ruleset_loads_into_the_kernel`].
#[test]
#[ignore = "runs inside a network namespace, started by ruleset_loads_into_the_kernel"]
fn in_namespace() {
    if env::var_os(CHILD_ENV).is_none() {
        eprintln!("skipped: only runs inside the test's own network namespace");
        return;
    }
    let (probe, last) = nftables::batch(&[], 1);
    if let Err(error) = apply_batch(&probe, last)
        && error.raw_os_error() == Some(EPROTONOSUPPORT)
    {
        eprintln!("skipped: no NETLINK_NETFILTER sockets here (emulator?): {error}");
        return;
    }
    let mut firewall = NftFirewall::new();

    // From scratch, with both protocols and families.
    let mappings = vec![
        mapping(Protocol::Tcp, 8080, "10.88.0.2", 80),
        mapping(Protocol::Udp, 5353, "10.88.0.3", 53),
        mapping(Protocol::Tcp, 443, "fd00:88::2", 8443),
    ];
    firewall.apply(&mappings).expect("first apply");
    check_listing(&mappings);

    // Replacing an existing table.
    let mappings = vec![mapping(Protocol::Udp, 9999, "10.88.0.9", 99)];
    firewall.apply(&mappings).expect("second apply");
    check_listing(&mappings);

    // Empty.
    firewall.apply(&[]).expect("empty apply");
    check_listing(&[]);

    // A batch the kernel rejects is reported, and the previous state stays in effect.
    let (mut batch, last) = nftables::batch(&[mapping(Protocol::Tcp, 1, "10.88.0.2", 1)], 500);
    // Corrupt the chain type of the NEWCHAIN message: "nat" becomes "nax".
    let position = batch
        .windows(4)
        .position(|w| w == b"nat\0")
        .expect("chain type");
    batch[position + 2] = b'x';
    let error = apply_batch(&batch, last).expect_err("kernel must reject the batch");
    eprintln!("rejected as expected: {error}");
    check_listing(&[]);
}

/// Compares `nft list table inet hafen` with the rendered ruleset, if `nft` is installed.
fn check_listing(expected: &[Mapping]) {
    let output = match Command::new("nft")
        .args(["list", "table", "inet", nftables::TABLE])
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
    let listed = String::from_utf8(output.stdout).expect("utf-8");
    assert_eq!(listed, nftables::render(expected));
}
