//! `cargo xtask kernel`: reproducible guest kernel build in a pinned Docker image.
//!
//! The build itself lives in `guest/kernel/scripts/build.sh`; this module only builds the
//! image, mounts the right directories and, with `--verify`, compares two independent builds.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::{Result, root, run};

/// Local tag of the build image (`guest/kernel/Dockerfile`).
const BUILD_IMAGE: &str = "hafen-kernel-build";

/// The guest is arm64; on Apple Silicon and the ARM CI runner this runs natively.
pub(crate) const PLATFORM: &str = "linux/arm64";

/// Parsed options of `cargo xtask kernel` and `cargo xtask rootfs`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    /// Build twice and compare.
    pub(crate) verify: bool,
    /// Parallel jobs; `None` means all CPUs of the Docker VM.
    pub(crate) jobs: Option<u32>,
}

impl Options {
    pub(crate) fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--verify" => options.verify = true,
                "--jobs" => {
                    let value = args.next().ok_or("--jobs needs a number")?;
                    let jobs = value.parse::<u32>().ok().filter(|&n| n > 0);
                    options.jobs =
                        Some(jobs.ok_or_else(|| format!("invalid --jobs value `{value}`"))?);
                }
                other => {
                    return Err(format!("unknown option `{other}` (see `cargo xtask help`)"));
                }
            }
        }
        Ok(options)
    }

    /// Job count of the `--verify` build: deliberately different from the first build.
    pub(crate) fn second_jobs(&self) -> u32 {
        match self.jobs {
            Some(n) if n > 1 => n / 2,
            _ => 2,
        }
    }
}

pub(crate) fn kernel(args: &[String]) -> Result {
    let options = Options::parse(args)?;
    let target = root().join("target/kernel");
    let cache = target.join("cache");
    fs::create_dir_all(&cache).map_err(|e| format!("cannot create {}: {e}", cache.display()))?;

    run(
        &docker(),
        &[
            "build",
            "--platform",
            PLATFORM,
            "--tag",
            BUILD_IMAGE,
            "guest/kernel",
        ],
    )?;

    build(&target, &cache, options.jobs)?;
    eprintln!("→ target/kernel/Image");
    if !options.verify {
        return Ok(());
    }

    // Second build from a fresh source tree, into its own directory and with a different job
    // count, so a parallelism-dependent result (e.g. BTF encoding order) would show up.
    let second = target.join("verify");
    build(&second, &cache, Some(options.second_jobs()))?;
    let (a, b) = (target.join("Image"), second.join("Image"));
    let same = read(&a)? == read(&b)?;
    let hash = fs::read_to_string(target.join("Image.sha256"))
        .map_err(|e| format!("cannot read Image.sha256: {e}"))?;
    let hash = hash.split_whitespace().next().unwrap_or_default();
    if same {
        eprintln!("✅ reproducible: both builds produced Image with SHA-256 {hash}");
        Ok(())
    } else {
        Err(format!(
            "not reproducible: {} and {} differ",
            a.display(),
            b.display()
        ))
    }
}

/// One clean kernel build into `out` (`build.sh` always starts from a fresh source tree).
fn build(out: &Path, cache: &Path, jobs: Option<u32>) -> Result {
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let src = root().join("guest/kernel");
    let mut args = vec![
        "run".to_owned(),
        "--rm".into(),
        "--platform".into(),
        PLATFORM.into(),
        "--env".into(),
        "HOME=/tmp".into(),
    ];
    // Output files belong to the caller, not root (matters on Linux; harmless on macOS).
    if let Some(user) = current_user() {
        args.extend(["--user".into(), user]);
    }
    if let Some(jobs) = jobs {
        args.extend(["--env".into(), format!("JOBS={jobs}")]);
    }
    for (host, container, mode) in [
        (src.as_path(), "/src", ":ro"),
        (cache, "/cache", ""),
        (out, "/out", ""),
    ] {
        args.extend([
            "--volume".into(),
            format!("{}:{container}{mode}", host.display()),
        ]);
    }
    args.extend([BUILD_IMAGE.into(), "/src/scripts/build.sh".into()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&docker(), &args)
}

pub(crate) fn docker() -> String {
    env::var("DOCKER").unwrap_or_else(|_| "docker".into())
}

/// `uid:gid` of the current user, from `id(1)` (xtask has no dependencies, so no libc).
pub(crate) fn current_user() -> Option<String> {
    let id = |flag: &str| -> Option<String> {
        let output = Command::new("id").arg(flag).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    Some(format!("{}:{}", id("-u")?, id("-g")?))
}

pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options> {
        Options::parse(&args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_options() {
        assert_eq!(parse(&[]), Ok(Options::default()));
        assert_eq!(
            parse(&["--verify", "--jobs", "8"]),
            Ok(Options {
                verify: true,
                jobs: Some(8)
            })
        );
    }

    #[test]
    fn rejects_bad_options() {
        assert!(parse(&["--jobs"]).is_err());
        assert!(parse(&["--jobs", "0"]).is_err());
        assert!(parse(&["--jobs", "many"]).is_err());
        assert!(parse(&["--release"]).is_err());
    }

    #[test]
    fn verify_build_uses_a_different_job_count() {
        for jobs in [None, Some(1), Some(2), Some(3), Some(16)] {
            let options = Options { verify: true, jobs };
            assert_ne!(Some(options.second_jobs()), jobs, "{jobs:?}");
            assert!(options.second_jobs() > 0);
        }
    }
}
