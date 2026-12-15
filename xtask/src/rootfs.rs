//! `cargo xtask rootfs`: reproducible guest root file system (erofs image) in a pinned Docker
//! image.
//!
//! The build itself lives in `guest/rootfs/scripts/build.sh`; this module only builds the image,
//! mounts the right directories and, with `--verify`, compares two independent builds.

use std::fs;
use std::path::Path;

use crate::kernel::{Options, PLATFORM, current_user, docker, read};
use crate::{Result, root, run};

/// Local tag of the build image (`guest/rootfs/Dockerfile`).
const BUILD_IMAGE: &str = "hafen-rootfs-build";

/// The image file `build.sh` writes into its output directory.
const IMAGE: &str = "rootfs.erofs";

/// Every image `build.sh` writes; `--verify` compares all of them.
const IMAGES: &[&str] = &[
    IMAGE,
    "selftest.erofs",
    "selftest-data.ext4",
    "selftest.tar",
];

pub(crate) fn rootfs(args: &[String]) -> Result {
    let options = Options::parse(args)?;
    let target = root().join("target/rootfs");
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
            "guest/rootfs",
        ],
    )?;

    build(&target, &cache, options.jobs)?;
    eprintln!("→ target/rootfs/{IMAGE}");
    if !options.verify {
        return Ok(());
    }

    // Second build with a fresh cargo target directory and staging tree, into its own directory
    // and with a different job count, so a parallelism-dependent result would show up.
    let second = target.join("verify");
    build(&second, &cache, Some(options.second_jobs()))?;
    for name in IMAGES {
        let (a, b) = (target.join(name), second.join(name));
        if read(&a)? != read(&b)? {
            return Err(format!(
                "not reproducible: {} and {} differ",
                a.display(),
                b.display()
            ));
        }
    }
    let hash = fs::read_to_string(target.join(format!("{IMAGE}.sha256")))
        .map_err(|e| format!("cannot read {IMAGE}.sha256: {e}"))?;
    let hash = hash.split_whitespace().next().unwrap_or_default();
    eprintln!(
        "✅ reproducible: both builds produced identical {} ({IMAGE} SHA-256 {hash})",
        IMAGES.join(", ")
    );
    Ok(())
}

/// One clean build into `out`.
fn build(out: &Path, cache: &Path, jobs: Option<u32>) -> Result {
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let args = run_args(&root(), cache, out, jobs, current_user().as_deref());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&docker(), &args)
}

/// Arguments of the `docker run` that executes `build.sh`.
fn run_args(
    workspace: &Path,
    cache: &Path,
    out: &Path,
    jobs: Option<u32>,
    owner: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "run".to_owned(),
        "--rm".into(),
        "--platform".into(),
        PLATFORM.into(),
    ];
    // build.sh runs as root (it creates /dev/console) and hands the output to the caller.
    if let Some(owner) = owner {
        args.extend(["--env".into(), format!("OWNER={owner}")]);
    }
    if let Some(jobs) = jobs {
        args.extend(["--env".into(), format!("JOBS={jobs}")]);
    }
    for (host, container, mode) in [
        (workspace, "/src", ":ro"),
        (cache, "/cache", ""),
        (out, "/out", ""),
    ] {
        args.extend([
            "--volume".into(),
            format!("{}:{container}{mode}", host.display()),
        ]);
    }
    args.extend([
        BUILD_IMAGE.into(),
        "/src/guest/rootfs/scripts/build.sh".into(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_the_workspace_read_only() {
        let args = run_args(
            Path::new("/w"),
            Path::new("/w/target/rootfs/cache"),
            Path::new("/w/target/rootfs"),
            None,
            None,
        );
        let volumes: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "--volume")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(
            volumes,
            [
                "/w:/src:ro",
                "/w/target/rootfs/cache:/cache",
                "/w/target/rootfs:/out"
            ]
        );
        assert!(!args.contains(&"--env".to_owned()));
        assert_eq!(
            args[args.len() - 2..],
            [BUILD_IMAGE, "/src/guest/rootfs/scripts/build.sh"]
        );
    }

    #[test]
    fn passes_owner_and_jobs() {
        let args = run_args(
            Path::new("/w"),
            Path::new("/c"),
            Path::new("/o"),
            Some(4),
            Some("501:20"),
        );
        let envs: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "--env")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(envs, ["OWNER=501:20", "JOBS=4"]);
        assert!(!args.contains(&"--user".to_owned()), "build.sh needs root");
    }
}
