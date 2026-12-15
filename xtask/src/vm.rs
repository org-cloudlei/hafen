//! VM commands (`initramfs`, `vm-test`, `bench-vm`, `bench-net`, `bench-fs`, internal
//! `run-signed`), kept in
//! their own module so `main.rs` only dispatches to them.

use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Result, cpio, guest, root};

const ENTITLEMENTS: &str = "crates/hafend/entitlements.plist";
/// Where `cargo xtask guest` puts hafen-init, relative to the workspace root.
const GUEST_INIT: &str = "target/aarch64-unknown-linux-musl/dist/hafen-init";
/// Where `cargo xtask initramfs` writes the archive, relative to the workspace root.
const INITRAMFS: &str = "target/aarch64-unknown-linux-musl/dist/initramfs.cpio";
/// The test-only guest binary of the network benchmark (`guest/hafen-netbench`).
const NETBENCH: &str = "target/aarch64-unknown-linux-musl/dist/hafen-netbench";
/// The network benchmark initramfs: `hafen-netbench` as `/init`, plus `hafen-init`.
const NETBENCH_INITRAMFS: &str = "target/aarch64-unknown-linux-musl/dist/initramfs-netbench.cpio";
/// The test-only guest binary of the file system benchmark (`guest/hafen-fsbench`).
const FSBENCH: &str = "target/aarch64-unknown-linux-musl/dist/hafen-fsbench";
/// The file system benchmark initramfs: `hafen-fsbench` as `/init`, plus `hafen-init`.
const FSBENCH_INITRAMFS: &str = "target/aarch64-unknown-linux-musl/dist/initramfs-fsbench.cpio";
/// Where `cargo xtask kernel` puts the guest kernel, relative to the workspace root.
const KERNEL: &str = "target/kernel/Image";
/// Where `cargo xtask rootfs` puts the root file system image, relative to the workspace root.
const ROOTFS: &str = "target/rootfs/rootfs.erofs";
/// The container self-test images `cargo xtask rootfs` writes next to the rootfs, and the
/// variables the VM test reads them from.
const SELFTEST_IMAGES: [(&str, &str); 3] = [
    ("HAFEN_TEST_SELFTEST", "selftest.erofs"),
    ("HAFEN_TEST_DATA_DISK", "selftest-data.ext4"),
    // The OCI image inside the self-test disk, for tests that import it through containerd.
    ("HAFEN_TEST_IMAGE", "selftest.tar"),
];
/// `e_machine` of aarch64 ELF files.
const EM_AARCH64: u16 = 183;

/// Entry point for the commands of this module; `args` follow the command name.
pub(crate) fn main(command: &str, args: &[String]) -> Result {
    match command {
        "initramfs" => initramfs(option(args, "--init")?.as_deref()),
        "vm-test" => vm_test(option(args, "--kernel")?, option(args, "--rootfs")?),
        "bench-vm" => {
            let (kernel, rest) = split_option(args, "--kernel")?;
            let (rootfs, rest) = split_option(&rest, "--rootfs")?;
            bench_vm(kernel, rootfs, &rest)
        }
        "bench-net" => {
            let (kernel, rest) = split_option(args, "--kernel")?;
            bench_net(kernel, &rest)
        }
        "bench-fs" => {
            let (kernel, rest) = split_option(args, "--kernel")?;
            bench_fs(kernel, &rest)
        }
        // Cargo runner for `vm-test`: `run-signed <test binary> <args>…`.
        "run-signed" => run_signed(args),
        other => Err(format!("unknown VM command `{other}`")),
    }
}

/// The value of `--name <value>` (or `--name=<value>`), if present.
fn option(args: &[String], name: &str) -> Result<Option<String>> {
    let prefix = format!("{name}=");
    for (i, arg) in args.iter().enumerate() {
        if arg == name {
            return args
                .get(i + 1)
                .cloned()
                .map(Some)
                .ok_or_else(|| format!("{name} needs a value"));
        }
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Ok(Some(value.to_owned()));
        }
    }
    Ok(None)
}

/// Removes `--name <value>` (or `--name=<value>`) from `args`: its value and the other arguments.
fn split_option(args: &[String], name: &str) -> Result<(Option<String>, Vec<String>)> {
    let value = option(args, name)?;
    let prefix = format!("{name}=");
    let mut rest = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
        } else if arg == name {
            skip_next = true;
        } else if !arg.starts_with(&prefix) {
            rest.push(arg.clone());
        }
    }
    Ok((value, rest))
}

fn run(command: &mut Command) -> Result {
    eprintln!("$ {command:?}");
    let status = command
        .current_dir(root())
        .status()
        .map_err(|e| format!("{command:?} could not be started: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} failed"))
    }
}

/// Ad-hoc signs `binary` with the Virtualization.framework entitlement (like `xtask sign`).
fn codesign(binary: &str) -> Result {
    run(Command::new("codesign").args([
        "--force",
        "--sign",
        "-",
        "--entitlements",
        ENTITLEMENTS,
        "--options",
        "runtime",
        binary,
    ]))
}

/// Checks that `bytes` look like a 64-bit little-endian aarch64 ELF executable.
fn check_aarch64_elf(bytes: &[u8]) -> Result {
    let is_elf = bytes.starts_with(b"\x7fELF");
    let class_64_le = bytes.get(4..6) == Some(&[2, 1]);
    let machine = bytes.get(18..20).map(|b| u16::from_le_bytes([b[0], b[1]]));
    if is_elf && class_64_le && machine == Some(EM_AARCH64) {
        Ok(())
    } else {
        Err("not an aarch64 Linux ELF binary".into())
    }
}

/// The entries of the test initramfs: `/init` plus `/dev/console`, which the kernel opens for
/// PID 1 before anything is mounted (devtmpfs is not auto-mounted on an initramfs).
fn initramfs_entries(init: Vec<u8>) -> Vec<cpio::Entry> {
    vec![
        cpio::Entry::dir("dev", 0o755),
        cpio::Entry::char_device("dev/console", 0o600, 5, 1),
        cpio::Entry::file("init", 0o755, init),
    ]
}

/// The entries of a benchmark initramfs: the test-only `server` as `/init` (it forks itself and
/// `exec`s `/hafen-init` as PID 1, see `guest/hafen-netbench` and `guest/hafen-fsbench`).
fn bench_entries(server: Vec<u8>, init: Vec<u8>) -> Vec<cpio::Entry> {
    vec![
        cpio::Entry::dir("dev", 0o755),
        cpio::Entry::char_device("dev/console", 0o600, 5, 1),
        cpio::Entry::file("init", 0o755, server),
        cpio::Entry::file("hafen-init", 0o755, init),
    ]
}

/// Reads a guest binary and checks that it is an aarch64 Linux ELF file.
fn read_guest_binary(path: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    check_aarch64_elf(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(bytes)
}

/// Builds `hafen-init` and the test-only guest `package` (`binary`) and packs them into the
/// benchmark initramfs `out`.
fn bench_initramfs(package: &str, binary: &str, out: &str) -> Result<PathBuf> {
    guest()?;
    run(Command::new(cargo_program()).args([
        "zigbuild",
        "--package",
        package,
        "--target",
        crate::GUEST_TARGET,
        "--profile",
        "dist",
        "--locked",
    ]))?;
    let server = read_guest_binary(&root().join(binary))?;
    let init = read_guest_binary(&root().join(GUEST_INIT))?;
    let archive = cpio::archive(&bench_entries(server, init))?;
    let path = root().join(out);
    fs::write(&path, archive).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    eprintln!("→ {out}");
    Ok(path)
}

/// The network benchmark initramfs (`guest/hafen-netbench`).
fn netbench_initramfs() -> Result<PathBuf> {
    bench_initramfs("hafen-netbench", NETBENCH, NETBENCH_INITRAMFS)
}

/// The file system benchmark initramfs (`guest/hafen-fsbench`).
fn fsbench_initramfs() -> Result<PathBuf> {
    bench_initramfs("hafen-fsbench", FSBENCH, FSBENCH_INITRAMFS)
}

fn initramfs(init: Option<&str>) -> Result {
    let init_path = if let Some(path) = init {
        PathBuf::from(path)
    } else {
        guest()?;
        root().join(GUEST_INIT)
    };
    let init =
        fs::read(&init_path).map_err(|e| format!("cannot read {}: {e}", init_path.display()))?;
    check_aarch64_elf(&init).map_err(|e| format!("{}: {e}", init_path.display()))?;
    let archive = cpio::archive(&initramfs_entries(init))?;
    let out = root().join(INITRAMFS);
    fs::write(&out, archive).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    eprintln!("→ {INITRAMFS}");
    Ok(())
}

/// The kernel for `vm-test` and `bench-vm`: `--kernel`, `$HAFEN_TEST_KERNEL`, or Hafen's own
/// kernel from `cargo xtask kernel`, if it has been built.
fn kernel_path(kernel: Option<String>) -> Result<PathBuf> {
    let built = root().join(KERNEL);
    let kernel = kernel
        .or_else(|| env::var("HAFEN_TEST_KERNEL").ok())
        .or_else(|| built.is_file().then(|| built.display().to_string()))
        .ok_or(
            "no kernel: run `cargo xtask kernel` first, or pass --kernel <path> \
                or set HAFEN_TEST_KERNEL (see crates/hafen-vmm/README.md)",
        )?;
    fs::canonicalize(&kernel).map_err(|e| format!("kernel {kernel}: {e}"))
}

/// The root file system image for `vm-test` and `bench-vm`: `--rootfs`, `$HAFEN_TEST_ROOTFS`, or
/// the image from `cargo xtask rootfs`. Not rebuilt here (that needs Docker and minutes), so
/// after changing `hafen-init`, run `cargo xtask rootfs` again; the initramfs is always fresh.
fn rootfs_path(rootfs: Option<String>) -> Result<PathBuf> {
    let built = root().join(ROOTFS);
    let rootfs = rootfs
        .or_else(|| env::var("HAFEN_TEST_ROOTFS").ok())
        .or_else(|| built.is_file().then(|| built.display().to_string()))
        .ok_or(
            "no root file system: run `cargo xtask rootfs` first (needs Docker), or pass \
                --rootfs <path> or set HAFEN_TEST_ROOTFS (see guest/rootfs/README.md)",
        )?;
    let path = fs::canonicalize(&rootfs).map_err(|e| format!("rootfs {rootfs}: {e}"))?;
    eprintln!(
        "rootfs: {} (rebuild it with `cargo xtask rootfs` after changing hafen-init)",
        path.display()
    );
    Ok(path)
}

/// Environment for cargo commands whose test or bench binaries create VMs: they run signed with
/// the entitlement (runner `xtask run-signed`), with the kernel, the root file system image and a
/// freshly built initramfs.
struct Signed {
    runner: String,
    kernel: PathBuf,
    rootfs: Option<PathBuf>,
}

impl Signed {
    fn new(kernel: Option<String>, rootfs: Option<String>) -> Result<Self> {
        let kernel = kernel_path(kernel)?;
        let rootfs = rootfs_path(rootfs)?;
        initramfs(None)?;
        Self::with(kernel, Some(rootfs))
    }

    fn with(kernel: PathBuf, rootfs: Option<PathBuf>) -> Result<Self> {
        let xtask = env::current_exe().map_err(|e| format!("cannot locate xtask: {e}"))?;
        let xtask = xtask.to_str().ok_or("the workspace path must be UTF-8")?;
        // Cargo splits the runner at whitespace.
        if xtask.contains(char::is_whitespace) {
            return Err("signed VM binaries do not work from a path with spaces".into());
        }
        Ok(Self {
            runner: format!("{xtask} run-signed"),
            kernel,
            rootfs,
        })
    }

    /// `cargo <args>` in this environment. The self-test images (`cargo xtask rootfs` writes
    /// them next to the rootfs) are passed when they exist.
    fn cargo(&self, args: &[&str]) -> Command {
        let mut command = Command::new(cargo_program());
        command
            .args(args)
            .env("CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER", &self.runner)
            .env("HAFEN_TEST_KERNEL", &self.kernel)
            .env("HAFEN_TEST_INITRAMFS", root().join(INITRAMFS));
        if let Some(rootfs) = &self.rootfs {
            command.env("HAFEN_TEST_ROOTFS", rootfs);
            for (name, file) in SELFTEST_IMAGES {
                let path = rootfs.with_file_name(file);
                if path.is_file() {
                    command.env(name, path);
                }
            }
        }
        command
    }
}

fn cargo_program() -> String {
    env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

fn vm_test(kernel: Option<String>, rootfs: Option<String>) -> Result {
    let signed = Signed::new(kernel, rootfs)?;
    // The NAT network test boots the network benchmark initramfs, the virtiofs test the file
    // system benchmark initramfs.
    let netbench = netbench_initramfs()?;
    let fsbench = fsbench_initramfs()?;
    // The hafend test drives the `hafen` CLI from the same build.
    run(Command::new(cargo_program()).args(["build", "--package", "hafen-cli", "--locked"]))?;
    // hafen-vmm and hafen-api-docker boot VMs in the test binary itself; hafend's test signs its
    // own copy of hafend.
    for (package, test) in [
        ("hafen-vmm", "boot"),
        ("hafen-api-docker", "containerd"),
        ("hafen-api-docker", "images"),
        ("hafend", "vm"),
    ] {
        run(signed
            .cargo(&[
                "test",
                "--package",
                package,
                "--test",
                test,
                "--locked",
                "--",
                "--ignored",
                "--nocapture",
            ])
            .env("HAFEN_NETBENCH_INITRAMFS", &netbench)
            .env("HAFEN_FSBENCH_INITRAMFS", &fsbench))?;
    }
    Ok(())
}

/// Runs the VM cold start and wake benchmark (`crates/hafen-vmm/benches/vm`) with the bench
/// profile (optimized); `args` go to the benchmark (`--help` lists them).
fn bench_vm(kernel: Option<String>, rootfs: Option<String>, args: &[String]) -> Result {
    let cwd = env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let args = absolute_paths(args, &cwd, &["-o", "--output", "--initramfs"]);
    let mut cargo_args = vec![
        "bench",
        "--package",
        "hafen-vmm",
        "--bench",
        "vm",
        "--locked",
        "--",
    ];
    cargo_args.extend(args.iter().map(String::as_str));
    run(&mut Signed::new(kernel, rootfs)?.cargo(&cargo_args))
}

/// Runs the network throughput benchmark (`crates/hafen-vmm/benches/net`) with the bench
/// profile; `args` go to the benchmark (`--help` lists them). Boots the network benchmark
/// initramfs, not the rootfs.
fn bench_net(kernel: Option<String>, args: &[String]) -> Result {
    let cwd = env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let args = absolute_paths(args, &cwd, &["-o", "--output", "--initramfs", "--console"]);
    let signed = Signed::with(kernel_path(kernel)?, None)?;
    let initramfs = netbench_initramfs()?;
    let mut cargo_args = vec![
        "bench",
        "--package",
        "hafen-vmm",
        "--bench",
        "net",
        "--locked",
        "--",
    ];
    cargo_args.extend(args.iter().map(String::as_str));
    run(signed
        .cargo(&cargo_args)
        .env("HAFEN_NETBENCH_INITRAMFS", initramfs))
}

/// Runs the virtiofs benchmark (`crates/hafen-vmm/benches/fs`) with the bench profile; `args` go
/// to the benchmark (`--help` lists them). Boots the file system benchmark initramfs.
fn bench_fs(kernel: Option<String>, args: &[String]) -> Result {
    let cwd = env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let args = absolute_paths(
        args,
        &cwd,
        &["-o", "--output", "--initramfs", "--console", "--dir"],
    );
    let signed = Signed::with(kernel_path(kernel)?, None)?;
    let initramfs = fsbench_initramfs()?;
    let mut cargo_args = vec![
        "bench",
        "--package",
        "hafen-vmm",
        "--bench",
        "fs",
        "--locked",
        "--",
    ];
    cargo_args.extend(args.iter().map(String::as_str));
    run(signed
        .cargo(&cargo_args)
        .env("HAFEN_FSBENCH_INITRAMFS", initramfs))
}

/// Makes the values of the path options `names` absolute against `cwd`: `cargo bench` runs the
/// benchmark in the package directory, not where `cargo xtask` was started.
fn absolute_paths(args: &[String], cwd: &Path, names: &[&str]) -> Vec<String> {
    let absolute = |value: &str| cwd.join(value).display().to_string();
    let mut out = Vec::with_capacity(args.len());
    let mut path_next = false;
    for arg in args {
        if path_next {
            out.push(absolute(arg));
            path_next = false;
            continue;
        }
        if names.contains(&arg.as_str()) {
            path_next = true;
            out.push(arg.clone());
        } else if let Some((name, value)) = arg.split_once('=')
            && names.contains(&name)
        {
            out.push(format!("{name}={}", absolute(value)));
        } else {
            out.push(arg.clone());
        }
    }
    out
}

/// Cargo runner: signs the test binary with the entitlements, then replaces this process with it.
fn run_signed(args: &[String]) -> Result {
    let (binary, rest) = args
        .split_first()
        .ok_or("run-signed needs the binary to run")?;
    codesign(binary)?;
    let error = Command::new(binary).args(rest).exec();
    Err(format!("cannot run {binary}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn option_reads_both_spellings() {
        assert_eq!(
            option(&args(&["--kernel", "/k"]), "--kernel"),
            Ok(Some("/k".into()))
        );
        assert_eq!(
            option(&args(&["--kernel=/k"]), "--kernel"),
            Ok(Some("/k".into()))
        );
        assert_eq!(option(&args(&[]), "--kernel"), Ok(None));
        assert!(option(&args(&["--kernel"]), "--kernel").is_err());
    }

    #[test]
    fn split_option_keeps_the_other_arguments() {
        let (kernel, rest) =
            split_option(&args(&["-n", "5", "--kernel", "/k", "--json"]), "--kernel").expect("ok");
        assert_eq!(kernel.as_deref(), Some("/k"));
        assert_eq!(rest, args(&["-n", "5", "--json"]));
        let (kernel, rest) =
            split_option(&args(&["--kernel=/k", "-s", "resume"]), "--kernel").expect("ok");
        assert_eq!(kernel.as_deref(), Some("/k"));
        assert_eq!(rest, args(&["-s", "resume"]));
        assert_eq!(
            split_option(&args(&["--json"]), "--kernel"),
            Ok((None, args(&["--json"])))
        );
    }

    #[test]
    fn path_options_become_absolute() {
        let out = absolute_paths(
            &args(&[
                "-o",
                "r.json",
                "--initramfs=i.cpio",
                "-n",
                "5",
                "--output",
                "/abs.json",
            ]),
            Path::new("/work"),
            &["-o", "--output", "--initramfs"],
        );
        assert_eq!(
            out,
            args(&[
                "-o",
                "/work/r.json",
                "--initramfs=/work/i.cpio",
                "-n",
                "5",
                "--output",
                "/abs.json"
            ])
        );
    }

    #[test]
    fn accepts_only_aarch64_elf() {
        let mut elf = vec![0; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
        assert_eq!(check_aarch64_elf(&elf), Ok(()));

        let mut x86 = elf.clone();
        x86[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(check_aarch64_elf(&x86).is_err());
        assert!(check_aarch64_elf(b"\xcf\xfa\xed\xfe").is_err(), "Mach-O");
        assert!(check_aarch64_elf(b"").is_err());
    }

    #[test]
    fn initramfs_has_console_before_init() {
        let entries = initramfs_entries(vec![1, 2, 3]);
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["dev", "dev/console", "init"]);
        assert_eq!(
            entries[1].kind,
            cpio::Kind::CharDevice { major: 5, minor: 1 }
        );
        assert_eq!(entries[2].perm, 0o755);
    }

    #[test]
    fn bench_initramfs_has_both_binaries() {
        let entries = bench_entries(vec![1], vec![2]);
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["dev", "dev/console", "init", "hafen-init"]);
        assert!(entries[2..].iter().all(|e| e.perm == 0o755));
    }
}
