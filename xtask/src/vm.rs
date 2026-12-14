//! VM test commands (`initramfs`, `vm-test`, internal `run-signed`), kept in their own module so
//! `main.rs` only dispatches to them.

use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use crate::{Result, cpio, guest, root};

const ENTITLEMENTS: &str = "crates/hafend/entitlements.plist";
/// Where `cargo xtask guest` puts hafen-init, relative to the workspace root.
const GUEST_INIT: &str = "target/aarch64-unknown-linux-musl/dist/hafen-init";
/// Where `cargo xtask initramfs` writes the archive, relative to the workspace root.
const INITRAMFS: &str = "target/aarch64-unknown-linux-musl/dist/initramfs.cpio";
/// Where `cargo xtask kernel` puts the guest kernel, relative to the workspace root.
const KERNEL: &str = "target/kernel/Image";
/// `e_machine` of aarch64 ELF files.
const EM_AARCH64: u16 = 183;

/// Entry point for the commands of this module; `args` follow the command name.
pub(crate) fn main(command: &str, args: &[String]) -> Result {
    match command {
        "initramfs" => initramfs(option(args, "--init")?.as_deref()),
        "vm-test" => vm_test(option(args, "--kernel")?),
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

fn vm_test(kernel: Option<String>) -> Result {
    // Default: Hafen's own kernel from `cargo xtask kernel`, if it has been built.
    let built = root().join(KERNEL);
    let kernel = kernel
        .or_else(|| env::var("HAFEN_TEST_KERNEL").ok())
        .or_else(|| built.is_file().then(|| built.display().to_string()))
        .ok_or(
            "no kernel: run `cargo xtask kernel` first, or pass --kernel <path> \
                or set HAFEN_TEST_KERNEL (see crates/hafen-vmm/README.md)",
        )?;
    let kernel = fs::canonicalize(&kernel).map_err(|e| format!("kernel {kernel}: {e}"))?;
    initramfs(None)?;
    let xtask = env::current_exe().map_err(|e| format!("cannot locate xtask: {e}"))?;
    let xtask = xtask.to_str().ok_or("the workspace path must be UTF-8")?;
    // Cargo splits the runner at whitespace.
    if xtask.contains(char::is_whitespace) {
        return Err("vm-test does not work from a path with spaces".into());
    }
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // The hafend test drives the `hafen` CLI from the same build.
    run(Command::new(&cargo).args(["build", "--package", "hafen-cli", "--locked"]))?;
    // hafen-vmm boots VMs in the test binary itself; hafend's test signs its own copy of hafend.
    for (package, test) in [("hafen-vmm", "boot"), ("hafend", "vm")] {
        run(Command::new(&cargo)
            .args([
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
            .env(
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER",
                format!("{xtask} run-signed"),
            )
            .env("HAFEN_TEST_KERNEL", &kernel)
            .env("HAFEN_TEST_INITRAMFS", root().join(INITRAMFS)))?;
    }
    Ok(())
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
}
