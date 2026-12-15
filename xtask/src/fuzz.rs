//! `cargo xtask fuzz`: runs the cargo-fuzz targets in `fuzz/` (libFuzzer, nightly only).
//!
//! The targets are the `[[bin]]` entries of `fuzz/Cargo.toml`. Each run starts from the
//! committed seeds (`fuzz/seeds/<target>`) and keeps what it finds in `fuzz/corpus/<target>`
//! (ignored by git); crashes land in `fuzz/artifacts/<target>`.

use std::env;
use std::fs;
use std::process::Command;

use crate::{Result, root};

const USAGE: &str = "\
cargo xtask fuzz [--time <seconds>] [--build] [--list] [<target>...]

Runs every fuzz target (or the ones named) for --time seconds each (default 60), one after the
other, and fails if any of them found a crash. --build only builds them; --list prints them.
Needs a nightly toolchain and cargo-fuzz: `rustup toolchain install nightly` and
`cargo install cargo-fuzz`. HAFEN_FUZZ_TOOLCHAIN picks another toolchain than `nightly`.";

/// The fuzz targets, from the `[[bin]]` sections of `fuzz/Cargo.toml`.
fn targets() -> Result<Vec<String>> {
    let manifest = root().join("fuzz/Cargo.toml");
    let text = fs::read_to_string(&manifest)
        .map_err(|e| format!("cannot read {}: {e}", manifest.display()))?;
    Ok(parse_targets(&text))
}

fn parse_targets(manifest: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut in_bin = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_bin = line == "[[bin]]";
        } else if in_bin
            && let Some(name) = line
                .strip_prefix("name")
                .map(str::trim_start)
                .and_then(|rest| rest.strip_prefix('='))
        {
            targets.push(name.trim().trim_matches('"').to_owned());
        }
    }
    targets
}

/// `cargo fuzz <args>` on the fuzz toolchain, from the repository root.
fn cargo_fuzz(toolchain: &str, args: &[&str]) -> Result {
    eprintln!("$ cargo +{toolchain} fuzz {}", args.join(" "));
    // `rustup run` instead of `cargo +toolchain`: inside `cargo xtask`, `cargo` may be the
    // pinned toolchain's binary rather than rustup's proxy.
    let status = Command::new("rustup")
        .args(["run", toolchain, "cargo", "fuzz"])
        .args(args)
        .env_remove("RUSTUP_TOOLCHAIN")
        .current_dir(root())
        .status()
        .map_err(|e| format!("`rustup` could not be started: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`cargo fuzz {}` failed", args.join(" ")))
    }
}

pub(crate) fn fuzz(args: &[String]) -> Result {
    let mut seconds = 60_u64;
    let mut build_only = false;
    let mut selected = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--time" => {
                seconds = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|&s| s > 0)
                    .ok_or("--time needs a positive number of seconds")?;
            }
            "--build" => build_only = true,
            "--list" => {
                for target in targets()? {
                    println!("{target}");
                }
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`\n\n{USAGE}"));
            }
            target => selected.push(target.to_owned()),
        }
    }
    let all = targets()?;
    if let Some(unknown) = selected.iter().find(|t| !all.contains(t)) {
        return Err(format!(
            "unknown fuzz target `{unknown}`; known: {}",
            all.join(", ")
        ));
    }
    let selected = if selected.is_empty() { all } else { selected };
    let toolchain = env::var("HAFEN_FUZZ_TOOLCHAIN").unwrap_or_else(|_| "nightly".into());

    cargo_fuzz(&toolchain, &["build"])?;
    if build_only {
        return Ok(());
    }
    let max_time = format!("-max_total_time={seconds}");
    let mut failed = Vec::new();
    for target in &selected {
        let corpus = format!("fuzz/corpus/{target}");
        let seeds = format!("fuzz/seeds/{target}");
        fs::create_dir_all(root().join(&corpus))
            .map_err(|e| format!("cannot create {corpus}: {e}"))?;
        let mut run = vec!["run", target.as_str(), corpus.as_str()];
        if root().join(&seeds).is_dir() {
            run.push(&seeds);
        }
        run.extend(["--", max_time.as_str()]);
        if cargo_fuzz(&toolchain, &run).is_err() {
            failed.push(target.as_str());
        }
    }
    if failed.is_empty() {
        eprintln!(
            "✅ {} fuzz target(s), {seconds} s each, no crash.",
            selected.len()
        );
        Ok(())
    } else {
        Err(format!(
            "fuzz targets failed: {} (inputs in fuzz/artifacts/<target>/; reproduce with \
             `cargo +nightly fuzz run <target> <file>`)",
            failed.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_targets;

    #[test]
    fn nightly_matrix_covers_every_target_once() {
        let mut targets = parse_targets(include_str!("../../fuzz/Cargo.toml"));
        let mut matrix: Vec<_> = include_str!("../../.github/workflows/fuzz.yml")
            .lines()
            .skip_while(|line| line.trim() != "target:")
            .skip(1)
            .map(str::trim)
            .map_while(|line| line.strip_prefix("- "))
            .collect();
        targets.sort_unstable();
        matrix.sort_unstable();
        assert_eq!(targets, matrix, "keep the nightly fuzz matrix in sync");
    }

    #[test]
    fn reads_bin_names_only() {
        let manifest = r#"
[package]
name = "hafen-fuzz"

[[bin]]
name = "dhcp"
path = "fuzz_targets/dhcp.rs"

[dependencies]
name = "not-a-target"

[[bin]]
name="docker_api"
"#;
        assert_eq!(parse_targets(manifest), ["dhcp", "docker_api"]);
    }
}
