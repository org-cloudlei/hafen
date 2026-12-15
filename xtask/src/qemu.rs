//! `cargo xtask qemu-test`: boots the guest under QEMU and runs the container self-test
//! (containerd + youki, #44) from the self-test disk that `cargo xtask rootfs` builds.
//!
//! QEMU stands in for Virtualization.framework where VZ is not available (a Linux host, CI
//! without a Mac). It uses the same kernel, rootfs and command line conventions; the devices
//! differ only in transport. On Apple Silicon it runs with HVF, on an arm64 Linux host with KVM,
//! anywhere else with TCG emulation (slow: minutes per boot). Three boots:
//!
//! 1. no data disk: `/var/lib` is a tmpfs;
//! 2. a fresh ext4 data disk (`hafen.data=`);
//! 3. the same data disk again: the image and the container left running in boot 2 must still
//!    be known, and the file system must have been unmounted cleanly (no journal recovery).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::{Result, root};

/// Upper bound per boot. TCG on a fast x86-64 host needs a few minutes.
const BOOT_TIMEOUT: Duration = Duration::from_mins(30);

/// Console lines every self-test boot must show, in this order.
const ORDERED: &[&str] = &[
    "hafen-init starting",
    "service=\"containerd\"",
    "selftest: ok: container output",
    "selftest: ok: default profile blocks unshare with EPERM",
    "selftest: ok: container blocks no signal",
    "selftest: ok: container pipe writer dies of SIGPIPE",
    "selftest: ok: youki manages the running container",
    "selftest: ok: exec pipe writer dies of SIGPIPE",
    "ended, restarting",
    "selftest: ok: containerd restarted by hafen-init, the container kept running",
    "selftest: ok: filtered container trapped SIGTERM",
    "selftest: container stopper running",
    "selftest: PASS",
    "selftest passed",
    "stopping containers",
    "selftest: container stopper got SIGTERM",
    "containers stopped",
    "stopping services",
    "goodbye",
];

/// One boot of the test.
struct Boot {
    name: &'static str,
    /// Attach the data disk (as `/dev/vdb`).
    data_disk: bool,
    /// Console lines this boot must show besides [`ORDERED`].
    expect: &'static [&'static str],
    /// Console lines it must not show.
    reject: &'static [&'static str],
}

const BOOTS: &[Boot] = &[
    Boot {
        name: "tmpfs",
        data_disk: false,
        expect: &["selftest: ok: /var/lib in memory"],
        reject: &[],
    },
    Boot {
        name: "data-disk",
        data_disk: true,
        expect: &["selftest: ok: /var/lib on the data disk"],
        reject: &["image already present"],
    },
    Boot {
        name: "data-disk-again",
        data_disk: true,
        expect: &[
            "selftest: ok: /var/lib on the data disk",
            "selftest: image already present: the data disk kept it across boots",
            "selftest: ok: removed the container left from the previous boot",
        ],
        reject: &["recovery complete"],
    },
];

/// Parsed options of `cargo xtask qemu-test`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    kernel: Option<String>,
    qemu: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--kernel" => &mut options.kernel,
                "--qemu" => &mut options.qemu,
                other => return Err(format!("unknown option `{other}` (see `cargo xtask help`)")),
            };
            *slot = Some(args.next().ok_or(format!("{arg} needs a value"))?.clone());
        }
        Ok(options)
    }
}

pub(crate) fn qemu_test(args: &[String]) -> Result {
    let options = Options::parse(args)?;
    let kernel = options
        .kernel
        .or_else(|| env::var("HAFEN_TEST_KERNEL").ok())
        .map_or_else(|| root().join("target/kernel/Image"), PathBuf::from);
    let images = root().join("target/rootfs");
    let rootfs = images.join("rootfs.erofs");
    let selftest = images.join("selftest.erofs");
    let data_template = images.join("data.ext4");
    for (path, how) in [
        (&kernel, "cargo xtask kernel"),
        (&rootfs, "cargo xtask rootfs"),
        (&selftest, "cargo xtask rootfs"),
        (&data_template, "cargo xtask rootfs"),
    ] {
        if !path.is_file() {
            return Err(format!("{} is missing: run `{how}` first", path.display()));
        }
    }
    let qemu = options
        .qemu
        .unwrap_or_else(|| "qemu-system-aarch64".to_owned());
    let accel = accelerator();
    let work = images.join("qemu-test");
    fs::create_dir_all(&work).map_err(|e| format!("cannot create {}: {e}", work.display()))?;
    let data = work.join("data.ext4");
    // A fresh copy of the empty data disk; boots 2 and 3 share it.
    copy_sparse(&data_template, &data)?;

    for boot in BOOTS {
        let console = work.join(format!("{}.log", boot.name));
        let mut disks = vec![Disk::read_only(&rootfs)];
        let mut cmdline = vec![
            "console=hvc0",
            "panic=-1",
            "root=/dev/vda",
            "rootfstype=erofs",
            "ro",
        ];
        if boot.data_disk {
            disks.push(Disk::writable(&data));
            cmdline.push("hafen.data=/dev/vdb");
            cmdline.push("hafen.selftest=/dev/vdc");
        } else {
            cmdline.push("hafen.selftest=/dev/vdb");
        }
        disks.push(Disk::read_only(&selftest));
        let args = qemu_args(accel, &kernel, &cmdline.join(" "), &disks, &console);
        eprintln!(
            "==> boot `{}` ({accel}): {qemu} {}",
            boot.name,
            args.join(" ")
        );
        let started = Instant::now();
        run_with_timeout(&qemu, &args, BOOT_TIMEOUT)?;
        let log = fs::read_to_string(&console)
            .map_err(|e| format!("cannot read {}: {e}", console.display()))?;
        check_log(&log, boot).map_err(|e| {
            format!(
                "boot `{}`: {e}\n--- console ({}) ---\n{log}",
                boot.name,
                console.display()
            )
        })?;
        eprintln!(
            "✅ boot `{}` passed in {:.0?} (console: {})",
            boot.name,
            started.elapsed(),
            console.display()
        );
    }
    Ok(())
}

/// The fastest accelerator QEMU has here.
fn accelerator() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "hvf"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64"))
        && Path::new("/dev/kvm").exists()
    {
        "kvm"
    } else {
        "tcg"
    }
}

struct Disk {
    path: PathBuf,
    read_only: bool,
}

impl Disk {
    fn read_only(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            read_only: true,
        }
    }

    fn writable(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            read_only: false,
        }
    }
}

/// QEMU arguments: an arm64 `virt` machine with the devices Hafen's guest uses under VZ
/// (virtio-blk disks in order, virtio-console on `hvc0`, virtio-rng), no firmware, no network,
/// and an exit instead of a reboot.
fn qemu_args(
    accel: &str,
    kernel: &Path,
    cmdline: &str,
    disks: &[Disk],
    console: &Path,
) -> Vec<String> {
    let cpu = if accel == "tcg" { "max" } else { "host" };
    let mut args: Vec<String> = [
        "-machine",
        "virt",
        "-accel",
        accel,
        "-cpu",
        cpu,
        "-smp",
        "2",
        "-m",
        "1024",
        "-nodefaults",
        "-no-reboot",
        "-display",
        "none",
        "-serial",
        "none",
        "-monitor",
        "none",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    args.extend(["-kernel".into(), kernel.display().to_string()]);
    args.extend(["-append".into(), cmdline.to_owned()]);
    for (i, disk) in disks.iter().enumerate() {
        let read_only = if disk.read_only { ",readonly=on" } else { "" };
        args.extend([
            "-drive".into(),
            format!(
                "if=none,id=disk{i},format=raw,file={}{read_only}",
                disk.path.display()
            ),
            "-device".into(),
            format!("virtio-blk-pci,drive=disk{i}"),
        ]);
    }
    args.extend([
        "-chardev".into(),
        format!("file,id=console,path={}", console.display()),
        "-device".into(),
        "virtio-serial-pci".into(),
        "-device".into(),
        "virtconsole,chardev=console".into(),
        "-device".into(),
        "virtio-rng-pci".into(),
    ]);
    args
}

/// Checks a console log against [`ORDERED`] and the boot's own expectations.
fn check_log(log: &str, boot: &Boot) -> Result {
    let mut from = 0;
    for line in ORDERED {
        match log[from..].find(line) {
            Some(at) => from += at + line.len(),
            None if log.contains(line) => return Err(format!("`{line}` is out of order")),
            None => return Err(format!("`{line}` is missing")),
        }
    }
    if let Some(line) = boot.expect.iter().find(|line| !log.contains(*line)) {
        return Err(format!("`{line}` is missing"));
    }
    if let Some(line) = boot.reject.iter().find(|line| log.contains(*line)) {
        return Err(format!("unexpected `{line}`"));
    }
    Ok(())
}

/// Runs `program` and waits for it to exit (the guest powers off), killing it after `timeout`.
/// Waiting polls once a second; this is a test driver, not the product.
fn run_with_timeout(program: &str, args: &[String], timeout: Duration) -> Result {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{program} failed: {status}")),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the guest did not power off within {timeout:?}"));
            }
            Ok(None) => thread::sleep(Duration::from_secs(1)),
            Err(e) => return Err(format!("cannot wait for {program}: {e}")),
        }
    }
}

/// Copies a sparse disk image without filling its holes (`cp` keeps them on Linux and macOS).
fn copy_sparse(from: &Path, to: &Path) -> Result {
    let _ = fs::remove_file(to);
    let mut cp = Command::new("cp");
    if cfg!(target_os = "linux") {
        cp.arg("--sparse=always");
    } else if cfg!(target_os = "macos") {
        // APFS clone: instant and sparse.
        cp.arg("-c");
    }
    let status = cp
        .arg(from)
        .arg(to)
        .status()
        .map_err(|e| format!("cannot run cp: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "cannot copy {} to {}",
            from.display(),
            to.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn parses_options() {
        assert_eq!(Options::parse(&[]), Ok(Options::default()));
        assert_eq!(
            Options::parse(&strings(&["--kernel", "/k", "--qemu", "/q"])),
            Ok(Options {
                kernel: Some("/k".into()),
                qemu: Some("/q".into())
            })
        );
        assert!(Options::parse(&strings(&["--kernel"])).is_err());
        assert!(Options::parse(&strings(&["--verify"])).is_err());
    }

    #[test]
    fn disks_keep_their_order_and_mode() {
        let args = qemu_args(
            "tcg",
            Path::new("/k/Image"),
            "console=hvc0 ro",
            &[
                Disk::read_only(Path::new("/r.erofs")),
                Disk::writable(Path::new("/d.ext4")),
            ],
            Path::new("/c.log"),
        );
        let drives: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "-drive")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(
            drives,
            [
                "if=none,id=disk0,format=raw,file=/r.erofs,readonly=on",
                "if=none,id=disk1,format=raw,file=/d.ext4",
            ]
        );
        let append = args.iter().position(|a| a == "-append").expect("-append");
        assert_eq!(args[append + 1], "console=hvc0 ro");
        assert!(args.contains(&"-no-reboot".to_owned()));
        assert!(
            args.contains(&"max".to_owned()),
            "TCG emulates a generic CPU"
        );
    }

    fn passing_log(extra: &str) -> String {
        let mut log = ORDERED.join("\n");
        log.push('\n');
        log.push_str(extra);
        log
    }

    #[test]
    fn checks_order_expectations_and_rejections() {
        let boot = &BOOTS[2];
        let good = passing_log(&boot.expect.join("\n"));
        assert_eq!(check_log(&good, boot), Ok(()));

        let missing = good.replace("selftest: PASS", "");
        assert!(check_log(&missing, boot).unwrap_err().contains("missing"));

        let swapped = good
            .replace("stopping services", "XX")
            .replace("stopping containers", "stopping services")
            .replace("XX", "stopping containers");
        assert!(check_log(&swapped, boot).unwrap_err().contains("order"));

        let recovered = format!("{good}\nEXT4-fs (vdb): recovery complete");
        assert!(
            check_log(&recovered, boot)
                .unwrap_err()
                .contains("unexpected")
        );

        assert!(check_log(&passing_log(""), boot).is_err(), "expect lines");
    }
}
