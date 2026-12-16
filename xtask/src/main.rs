//! Build automation: `cargo xtask <command>`.
//!
//! Everything CI does can be run locally with the same commands.

mod compose;
mod cpio;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod dev;
mod fuzz;
mod install;
mod moby;
mod vm;

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

mod kernel;
mod qemu;
mod rootfs;

const GUEST_TARGET: &str = "aarch64-unknown-linux-musl";

const HELP: &str = "\
cargo xtask <command>

Commands:
  setup         Enable git hooks and check required tools
  ci            Run all CI checks locally: fmt, clippy (host + guest), tests, cargo-deny
                (the fuzz targets need nightly: `fuzz`)
  fmt           Format the code
  dev [--release]
                Open the macOS prototype with a local hafend. Builds missing guest files in
                target/ using Docker. Ctrl-C stops a daemon started by this command.
  guest         Build hafen-init for the guest VM (static, aarch64-linux-musl)
  kernel [--verify] [--jobs N]
                Build the guest kernel in Docker → target/kernel/Image (uncompressed arm64);
                --verify builds it twice from scratch and fails unless both are identical
  rootfs [--verify] [--jobs N]
                Build the guest root file system in Docker → target/rootfs/rootfs.erofs
                (hafen-init, containerd, youki, buildkitd on a read-only erofs image), plus the
                empty data disk template data.ext4 and the container self-test disk
                selftest.erofs; --verify as for kernel
  install-vm [--no-build] [--kernel <path>] [--rootfs <path>] [--data <path>] [--dir <path>]
                Build kernel and rootfs (as above) and install them atomically into ~/.hafen/vm,
                where hafend boots them from (Image, rootfs.erofs, and the data disk template
                data.ext4; an existing data disk data.img is never touched); --no-build installs
                the existing target/kernel/Image and target/rootfs/{rootfs.erofs,data.ext4},
                --kernel/--rootfs/--data install the given files instead (the template defaults
                to the data.ext4 next to a given rootfs)
  qemu-test [--kernel <path>] [--qemu <binary>]
                Boot the guest under QEMU (HVF on a Mac, KVM on arm64 Linux, else TCG) and run
                the container self-test (containerd + youki) without and with a data disk;
                needs target/kernel/Image (or --kernel) and the `rootfs` outputs
  moby <list|build|run> [options]
                Moby's integration tests (pinned release, curated list in tests/moby/suite.txt)
                against a Docker-compatible engine, by default the running hafend; results as
                JSON + Markdown, --publish updates the docs dashboard;
                `cargo xtask moby help` lists the options, see tests/moby/README.md
  compose <list|build|run> [options]
                Docker Compose's own E2E tests (pinned release, every test of pkg/e2e, areas and
                missing dependencies in tests/compose/e2e.txt) against an explicitly named, empty
                engine; `cargo xtask compose help` lists the options, see tests/compose/README.md
  sign [--release]
                Ad-hoc sign hafend with entitlements (required for Virtualization.framework)
  initramfs [--init <path>]
                Pack hafen-init as /init into a test initramfs (builds it unless --init)
  vm-test [--kernel <path>] [--rootfs <path>]
                Boot real VMs: hafen-vmm with hafen-init over vsock (rootfs and initramfs), and
                the signed hafend VM lifecycle with `hafen status` (kernel from --kernel,
                HAFEN_TEST_KERNEL or target/kernel/Image; rootfs from --rootfs,
                HAFEN_TEST_ROOTFS or target/rootfs/rootfs.erofs; see crates/hafen-vmm/README.md)
  bench-vm [--kernel <path>] [--rootfs <path>] [<benchmark options>]
                Measure VM cold start and wake through hafen-vmm (signed, optimized build);
                `cargo xtask bench-vm --help` lists the options, see bench/methodology.md
  bench-net [--kernel <path>] [<benchmark options>]
                Measure host ↔ guest network throughput (virtio-net NAT + DNAT, vsock) through
                hafen-vmm, booting the test-only guest/hafen-netbench initramfs;
                `cargo xtask bench-net --help` lists the options, see bench/network.md
  fuzz [--time <seconds>] [--build] [--list] [<target>...]
                Run the cargo-fuzz targets in fuzz/ (default: all, 60 s each) from their seeds;
                needs nightly and cargo-fuzz (`cargo xtask fuzz --help`, fuzz/README.md)
  bench-fs [--kernel <path>] [<benchmark options>]
                Measure virtiofs bind mounts (1 GiB sequential read, an npm-install-like
                many-small-files workload vs. native macOS) through hafen-vmm, booting the
                test-only guest/hafen-fsbench initramfs; `cargo xtask bench-fs --help` lists the
                options, see bench/fs.md
";

pub(crate) type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("setup") => setup(),
        Some("ci") => ci(),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Some("dev") => dev::start(&args[1..]),
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        Some("dev") => Err("the desktop prototype requires an Apple Silicon Mac".into()),
        Some("fmt") => cargo(&["fmt", "--all"])
            .and_then(|()| cargo(&["fmt", "--all", "--manifest-path", "fuzz/Cargo.toml"])),
        Some("fuzz") => fuzz::fuzz(&args[1..]),
        Some("guest") => guest(),
        Some("kernel") => kernel::kernel(&args[1..]),
        Some("rootfs") => rootfs::rootfs(&args[1..]),
        Some("install-vm") => install::install_vm(&args[1..]),
        Some("qemu-test") => qemu::qemu_test(&args[1..]),
        Some("moby") => moby::main(&args[1..]),
        Some("compose") => compose::main(&args[1..]),
        Some("sign") => sign(args.iter().any(|a| a == "--release")),
        Some(
            command @ ("initramfs" | "vm-test" | "bench-vm" | "bench-net" | "bench-fs"
            | "run-signed"),
        ) => vm::main(command, &args[1..]),
        Some("-h" | "--help" | "help") | None => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command `{other}`\n\n{HELP}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the workspace")
        .to_path_buf()
}

pub(crate) fn run(program: &str, args: &[&str]) -> Result {
    eprintln!("$ {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(root())
        .status()
        .map_err(|e| format!("`{program}` could not be started: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{program} {}` failed", args.join(" ")))
    }
}

fn cargo(args: &[&str]) -> Result {
    run(&env::var("CARGO").unwrap_or_else(|_| "cargo".into()), args)
}

fn has_cargo_subcommand(name: &str) -> bool {
    Command::new("cargo")
        .args([name, "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn has_program(name: &str, version_arg: &str) -> bool {
    Command::new(name)
        .arg(version_arg)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn setup() -> Result {
    run("git", &["config", "core.hooksPath", ".githooks"])?;
    let mut missing = Vec::new();
    for tool in ["nextest", "deny", "zigbuild"] {
        if !has_cargo_subcommand(tool) {
            missing.push(format!("cargo-{tool}"));
        }
    }
    if !has_program("zig", "version") {
        missing.push("zig".into());
    }
    if missing.is_empty() {
        eprintln!("✅ All set.");
        Ok(())
    } else {
        Err(format!(
            "missing: {}\n→ install with: brew bundle",
            missing.join(", ")
        ))
    }
}

fn ci() -> Result {
    cargo(&["fmt", "--all", "--check"])?;
    // The fuzz crate is its own workspace (nightly only); formatting it needs no nightly.
    cargo(&[
        "fmt",
        "--all",
        "--check",
        "--manifest-path",
        "fuzz/Cargo.toml",
    ])?;
    cargo(&[
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    // Check guest code (cfg(target_os = "linux")) against the Linux target, and hafen-vmm without
    // its macOS backend (the Hypervisor trait is platform-independent). Clippy does not link, but
    // hafen-init's TLS (rustls on ring) compiles C for the guest: on the Mac through zig
    // (`cargo-zigbuild clippy`), on Linux with the compiler in `CC_aarch64_unknown_linux_musl`
    // (CI: `musl-gcc`).
    let guest_clippy = |args: &[&str]| {
        if cfg!(target_os = "macos") {
            if !has_cargo_subcommand("zigbuild") {
                return Err("cargo-zigbuild missing → brew bundle".into());
            }
            run("cargo-zigbuild", &[&["clippy"], args].concat())
        } else {
            cargo(&[&["clippy"], args].concat())
        }
    };
    guest_clippy(&[
        "--package",
        "hafen-fsbench",
        "--package",
        "hafen-init",
        "--package",
        "hafen-netbench",
        "--package",
        "hafen-vmm",
        "--target",
        GUEST_TARGET,
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    if has_cargo_subcommand("nextest") {
        cargo(&["nextest", "run", "--workspace", "--locked"])?;
    } else {
        eprintln!("note: cargo-nextest missing, falling back to `cargo test` (brew bundle)");
        cargo(&[
            "test",
            "--workspace",
            "--locked",
            "--lib",
            "--bins",
            "--tests",
        ])?;
    }
    cargo(&["test", "--workspace", "--locked", "--doc"])?;
    if has_cargo_subcommand("deny") {
        cargo(&["deny", "check"])?;
    } else {
        eprintln!("note: cargo-deny missing, skipping license/advisory checks");
    }
    Ok(())
}

fn guest() -> Result {
    if !has_cargo_subcommand("zigbuild") {
        return Err("cargo-zigbuild missing → brew bundle".into());
    }
    cargo(&[
        "zigbuild",
        "--package",
        "hafen-init",
        "--target",
        GUEST_TARGET,
        "--profile",
        "dist",
    ])?;
    eprintln!("→ target/{GUEST_TARGET}/dist/hafen-init");
    Ok(())
}

fn sign(release: bool) -> Result {
    let profile = if release { "release" } else { "debug" };
    let mut build = vec!["build", "--package", "hafend"];
    if release {
        build.push("--release");
    }
    cargo(&build)?;
    let binary = format!("target/{profile}/hafend");
    run(
        "codesign",
        &[
            "--force",
            "--sign",
            "-",
            "--entitlements",
            "crates/hafend/entitlements.plist",
            "--options",
            "runtime",
            &binary,
        ],
    )?;
    eprintln!("→ {binary} (ad-hoc signed)");
    Ok(())
}
