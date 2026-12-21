//! The threaded NAPI switch ([`hafen_init::napi`]) against a real kernel (Linux only): devices
//! with and without NAPI instances, the value read back, the kernel threads it starts, and the
//! work they do.
//!
//! The test re-runs itself in a fresh user, network and mount namespace (`unshare --user
//! --map-root-user --net --mount`, with that network namespace's own `sysfs` on `/sys`), as
//! `tests/nftables.rs` does: nothing outside these namespaces changes. A veth pair stands in for
//! the uplink: with GRO on, veth receives through NAPI like virtio-net. The sending end lives in
//! a second network namespace of a sender thread, so the traffic crosses the pair instead of
//! the loopback device. This checks the switch,
//! not its effect on throughput: veth receives on the sending CPU, unlike the guest's virtio
//! interrupt (`bench/network.md`). Skipped where unprivileged user namespaces, `ip` or
//! `ethtool` are missing.
#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;

use hafen_init::napi::{Enabled, NapiError, enable_threaded, napi_threads};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::unistd::gettid;

/// Set in the child that runs inside the namespace.
const CHILD_ENV: &str = "HAFEN_NAPI_NETNS";

#[test]
fn threaded_napi_in_a_real_kernel() {
    let exe = env::current_exe().expect("test binary");
    let output = match Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--mount", "--"])
        .arg(exe)
        .args([
            "--exact",
            "in_namespace",
            "--include-ignored",
            "--nocapture",
            "--test-threads",
            "1",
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
}

/// Runs only inside the namespace created by [`threaded_napi_in_a_real_kernel`].
#[test]
#[ignore = "runs inside a network namespace, started by threaded_napi_in_a_real_kernel"]
fn in_namespace() {
    if env::var_os(CHILD_ENV).is_none() {
        eprintln!("skipped: only runs inside the test's own network namespace");
        return;
    }
    let setup = [
        "link add hn0 type veth peer name hn1",
        "link add hd0 type dummy",
        "addr add 10.79.0.2/30 dev hn1",
        "link set hn1 up",
        "link set hd0 up",
        "link set lo up",
    ];
    for args in setup {
        if !run("ip", args) {
            return;
        }
    }
    // The namespace's own view of /sys/class/net.
    mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .expect("sysfs of this network namespace on /sys");
    let sys = Path::new("/sys");
    let proc = Path::new("/proc");
    let threaded = |name: &str| {
        fs::read_to_string(sys.join("class/net").join(name).join("threaded"))
            .expect("threaded file")
            .trim()
            .to_owned()
    };

    // Devices without NAPI instances refuse; the setting stays at the kernel's default.
    for device in ["hd0", "hn1"] {
        let error = enable_threaded(sys, device).expect_err(device);
        assert!(
            matches!(error, NapiError::Refused { .. }),
            "{device}: {error}"
        );
        assert_eq!(threaded(device), "0", "{device}");
        assert_eq!(napi_threads(proc, device).expect("proc"), Vec::<u32>::new());
    }
    let missing = enable_threaded(sys, "eth9").expect_err("no such device");
    assert!(
        matches!(missing, NapiError::Unsupported { .. }),
        "{missing}"
    );

    // GRO gives veth's receive side a NAPI instance, like virtio-net's.
    if !run("ethtool", "-K hn1 gro on") {
        return;
    }
    assert_eq!(enable_threaded(sys, "hn1").expect("enabled"), Enabled::Now);
    assert_eq!(threaded("hn1"), "1");
    let threads = napi_threads(proc, "hn1").expect("proc");
    assert!(!threads.is_empty(), "no napi/hn1-* kernel thread");
    assert_eq!(
        enable_threaded(sys, "hn1").expect("still enabled"),
        Enabled::Already
    );
    // The kernel's default can be restored (the fallback writes this), and enabled again.
    fs::write(sys.join("class/net/hn1/threaded"), "0").expect("reset");
    assert_eq!(threaded("hn1"), "0");
    assert_eq!(
        enable_threaded(sys, "hn1").expect("enabled again"),
        Enabled::Now
    );
    let threads = napi_threads(proc, "hn1").expect("proc");
    assert!(!threads.is_empty(), "no napi/hn1-* kernel thread");

    // The receive processing now runs in those threads: their CPU time grows with traffic.
    let before = cpu_ticks(proc, &threads);
    transfer(1 << 30);
    let after = cpu_ticks(proc, &threads);
    assert!(
        after > before,
        "napi/hn1-* threads did no work: {before} → {after} ticks"
    );
    println!("napi/hn1-* threads {threads:?}: {before} → {after} clock ticks for 1 GiB");

    // The sender's namespace has ended and taken the pair with it.
}

/// Runs `program args`; false (and a `skipped:` line) if the program is missing.
fn run(program: &str, args: &str) -> bool {
    match Command::new(program).args(args.split_whitespace()).status() {
        Ok(status) => {
            assert!(status.success(), "{program} {args}: {status}");
            true
        }
        Err(error) => {
            eprintln!("skipped: cannot run {program}: {error}");
            false
        }
    }
}

/// User and system time of `pids` in clock ticks (`/proc/<pid>/stat` fields 14 and 15).
fn cpu_ticks(proc: &Path, pids: &[u32]) -> u64 {
    pids.iter()
        .map(|pid| {
            let stat = fs::read_to_string(proc.join(pid.to_string()).join("stat")).expect("stat");
            // After the command name in parentheses: state is field 3, utime 14, stime 15.
            let rest = &stat[stat.rfind(')').expect("comm") + 2..];
            let fields: Vec<&str> = rest.split_whitespace().collect();
            fields[11].parse::<u64>().expect("utime") + fields[12].parse::<u64>().expect("stime")
        })
        .sum()
}

/// Sends `bytes` over TCP from hn0 (10.79.0.1, moved into a sender thread's own network
/// namespace) to 10.79.0.2 on hn1 and waits until all arrived.
fn transfer(bytes: usize) {
    let listener = TcpListener::bind((Ipv4Addr::new(10, 79, 0, 2), 0)).expect("listen");
    let port = listener.local_addr().expect("address").port();
    let (tid_tx, tid_rx) = mpsc::channel();
    let (moved_tx, moved_rx) = mpsc::channel::<()>();
    let sender = thread::spawn(move || {
        // A network namespace for this thread only; `ip` started from it inherits it.
        unshare(CloneFlags::CLONE_NEWNET).expect("sender's network namespace");
        tid_tx.send(gettid()).expect("tid");
        moved_rx.recv().expect("hn0 moved");
        for args in ["addr add 10.79.0.1/30 dev hn0", "link set hn0 up"] {
            assert!(run("ip", args), "ip went missing");
        }
        // veth passes TSO-sized packets past the receiver's NAPI; MTU-sized ones, as virtio-net
        // receives them from the host, go through it.
        assert!(run("ethtool", "-K hn0 tso off"), "ethtool went missing");
        let mut stream = TcpStream::connect((Ipv4Addr::new(10, 79, 0, 2), port)).expect("connect");
        let chunk = vec![0_u8; 1 << 20];
        for _ in 0..bytes / chunk.len() {
            stream.write_all(&chunk).expect("write");
        }
    });
    let tid = tid_rx.recv().expect("sender started");
    assert!(
        run("ip", &format!("link set hn0 netns {tid}")),
        "ip went missing"
    );
    moved_tx.send(()).expect("sender waits");
    let (mut stream, _) = listener.accept().expect("accept");
    let mut buffer = vec![0_u8; 1 << 20];
    let mut received = 0;
    loop {
        match stream.read(&mut buffer).expect("read") {
            0 => break,
            n => received += n,
        }
    }
    sender.join().expect("sender");
    assert_eq!(received, bytes);
}
