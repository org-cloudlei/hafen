//! The engine the Compose suite runs against, and the guards that keep it off engines it must
//! not touch.
//!
//! The suite creates, stops and removes containers, networks and volumes, and removes images
//! by name (`rmi -f custom-nginx`, …). So the harness only runs against an engine that is
//!
//! 1. named explicitly with `--docker-host` (never `DOCKER_HOST`, a docker context or a default
//!    socket),
//! 2. Hafen, unless `--reference` says a non-Hafen engine is meant on purpose, and
//! 3. empty: no containers and no volumes, unless `--allow-nonempty`.
//!
//! The test binary does not inherit the caller's environment. It gets its own `HOME` with one
//! docker context for that engine (`DOCKER_CONTEXT`), the pinned docker CLI and buildx and
//! a private `config.json`, and nothing else: no `DOCKER_HOST`, `DOCKER_CONFIG`, `COMPOSE_*`,
//! credentials or credential helpers of the user.
//! Compose's test framework passes only `DOCKER_CONTEXT` to the CLI, not `DOCKER_HOST`, and copies
//! the contexts from `$HOME/.docker/contexts`.

use std::fs;
use std::path::Path;

use crate::Result;
use crate::moby::json::{self, Value, object};

/// Name of the docker context the suite uses.
pub(crate) const CONTEXT: &str = "hafen-compose-e2e";
/// SHA-256 of `CONTEXT`: the docker CLI keeps a context's metadata in
/// `contexts/meta/<sha256 of its name>/meta.json`.
const CONTEXT_DIGEST: &str = "afca8c680f0a7e6c4556da489c82dabe1cf515c991f508fd385db7e734ae8151";

/// What the engine reported before the run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Observed {
    /// `Platform.Name` of `/version`.
    pub(crate) platform: String,
    pub(crate) containers: usize,
    pub(crate) volumes: usize,
}

impl Observed {
    /// From the bodies of `GET /version`, `GET /containers/json?all=1` and `GET /volumes`.
    pub(crate) fn parse(version: &str, containers: &str, volumes: &str) -> Result<Self> {
        let parse = |what: &str, text: &str| {
            json::parse(text).map_err(|e| format!("{what}: not JSON ({e}): {}", text.trim()))
        };
        let platform = parse("GET /version", version)?
            .get("Platform")
            .map_or_else(String::new, |p| p.str_or_empty("Name"));
        let containers = match parse("GET /containers/json", containers)? {
            Value::Array(list) => list.len(),
            _ => return Err("GET /containers/json: not a list".into()),
        };
        let volumes = match parse("GET /volumes", volumes)?.get("Volumes") {
            Some(Value::Array(list)) => list.len(),
            Some(Value::Null) | None => 0,
            Some(_) => return Err("GET /volumes: `Volumes` is not a list".into()),
        };
        Ok(Observed {
            platform,
            containers,
            volumes,
        })
    }
}

/// How the caller vouched for the engine.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Consent {
    /// `--reference`: a non-Hafen engine is meant.
    pub(crate) reference: bool,
    /// `--allow-nonempty`: the engine may hold containers and volumes.
    pub(crate) nonempty: bool,
}

pub(crate) fn is_hafen(platform: &str) -> bool {
    platform.starts_with("Hafen")
}

/// Refuses engines the suite must not run against.
pub(crate) fn check(host: &str, observed: &Observed, consent: Consent) -> Result {
    let name = if observed.platform.is_empty() {
        "an engine without a platform name"
    } else {
        observed.platform.as_str()
    };
    if !is_hafen(&observed.platform) && !consent.reference {
        return Err(format!(
            "{host} is {name}, not Hafen. The suite removes containers, networks, volumes and \
             images there. Pass --reference to run it against a non-Hafen engine on purpose."
        ));
    }
    if (observed.containers > 0 || observed.volumes > 0) && !consent.nonempty {
        return Err(format!(
            "{host} ({name}) holds {} container(s) and {} volume(s). The suite removes what it \
             creates, but also images by name and whole projects. Use an empty engine \
             (tests/compose/e2e.sh starts a private hafend), or pass --allow-nonempty.",
            observed.containers, observed.volumes
        ));
    }
    Ok(())
}

/// The context's `meta.json` for the engine at `host` (`unix://…` or `tcp://…`).
fn context_meta(host: &str) -> String {
    object([
        ("Name", CONTEXT.into()),
        (
            "Metadata",
            object([(
                "Description",
                "Engine under test of cargo xtask compose".into(),
            )]),
        ),
        (
            "Endpoints",
            object([(
                "docker",
                object([("Host", host.into()), ("SkipTLSVerify", Value::Bool(false))]),
            )]),
        ),
    ])
    .to_pretty()
}

/// Creates the test binary's `HOME`: the context for `host` and the buildx plugin. Anything left
/// from an earlier run is replaced.
pub(crate) fn prepare_home(home: &Path, host: &str, buildx: &Path) -> Result {
    // --out is caller-selected. Never remove an existing Docker configuration through
    // a symlink left in the run directory.
    if home.is_symlink() {
        return Err(format!(
            "refusing a symlink for the test home: {}",
            home.display()
        ));
    }
    let docker = home.join(".docker");
    if docker.exists() {
        fs::remove_dir_all(&docker)
            .map_err(|e| format!("cannot remove {}: {e}", docker.display()))?;
    }
    let meta = docker.join("contexts/meta").join(CONTEXT_DIGEST);
    let plugins = docker.join("cli-plugins");
    for dir in [&meta, &plugins] {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    crate::moby::write(&meta.join("meta.json"), &context_meta(host))?;
    // Compose's framework copies this file into each test's config directory only when it is
    // *missing* (an inverted check in `copyLocalConfig`), so it must exist or every test fails
    // in `NewCLI`. An empty auths map lets Docker pick a system credential helper.
    // The reserved .invalid hostname keeps credentials in the disposable config.
    crate::moby::write(
        &docker.join("config.json"),
        r#"{"auths":{"placeholder.invalid":{}}}"#,
    )?;
    let plugin = plugins.join("docker-buildx");
    fs::copy(buildx, &plugin).map_err(|e| format!("cannot copy {}: {e}", buildx.display()))?;
    Ok(())
}

/// The test binary's complete environment (it starts from an empty one).
///
/// Tests bind-mount directories from `t.TempDir()`. Keep `TMPDIR` inside the shared
/// `target/compose` directory so the guest can see them.
pub(crate) fn environment(
    home: &Path,
    bin: &Path,
    tmp: &Path,
    system_path: &str,
    inherited: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("HOME".to_owned(), home.display().to_string()),
        ("DOCKER_CONTEXT".to_owned(), CONTEXT.to_owned()),
        // The pinned docker CLI first; the rest for `sh`, `tar`, … the tests call.
        (
            "PATH".to_owned(),
            format!("{}:{system_path}", bin.display()),
        ),
        ("TMPDIR".to_owned(), tmp.display().to_string()),
    ];
    for key in ["USER", "LANG", "LC_ALL"] {
        if let Some(value) = inherited(key).filter(|v| !v.is_empty()) {
            env.push((key.to_owned(), value));
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(platform: &str, containers: usize, volumes: usize) -> Observed {
        Observed {
            platform: platform.into(),
            containers,
            volumes,
        }
    }

    #[test]
    fn parses_what_the_engine_reports() {
        let seen = Observed::parse(
            r#"{"Platform":{"Name":"Hafen 0.1.0"},"Version":"0.1.0"}"#,
            r#"[{"Id":"a"},{"Id":"b"}]"#,
            r#"{"Volumes":null,"Warnings":[]}"#,
        )
        .unwrap();
        assert_eq!(seen, observed("Hafen 0.1.0", 2, 0));
        let seen = Observed::parse("{}", "[]", r#"{"Volumes":[{"Name":"v"}]}"#).unwrap();
        assert_eq!(seen, observed("", 0, 1));
        assert!(Observed::parse("{}", "{}", "{}").is_err());
        assert!(Observed::parse("page not found", "[]", "{}").is_err());
    }

    #[test]
    fn runs_only_against_an_empty_hafen_by_default() {
        let host = "unix:///tmp/hfc.x/docker.sock";
        let none = Consent::default();
        assert!(check(host, &observed("Hafen 0.1.0", 0, 0), none).is_ok());

        let docker = observed("Docker Engine - Community", 0, 0);
        let error = check(host, &docker, none).unwrap_err();
        assert!(error.contains("not Hafen") && error.contains("--reference"));
        let reference = Consent {
            reference: true,
            nonempty: false,
        };
        assert!(check(host, &docker, reference).is_ok());
        assert!(check(host, &observed("", 0, 0), none).is_err());

        let busy = observed("Hafen 0.1.0", 3, 1);
        let error = check(host, &busy, none).unwrap_err();
        assert!(error.contains("3 container(s) and 1 volume(s)"));
        assert!(error.contains("--allow-nonempty"));
        let nonempty = Consent {
            reference: false,
            nonempty: true,
        };
        assert!(check(host, &busy, nonempty).is_ok());
        assert!(check(host, &observed("Docker", 1, 0), nonempty).is_err());
    }

    #[test]
    fn the_context_digest_matches_its_name() {
        let dir = std::env::temp_dir().join(format!("hafen-compose-ctx-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("name");
        fs::write(&file, CONTEXT).unwrap();
        let digest = crate::moby::sha256(&file);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(digest.unwrap(), CONTEXT_DIGEST);
    }

    #[test]
    fn writes_an_isolated_home() {
        let dir = std::env::temp_dir().join(format!("hafen-compose-home-{}", std::process::id()));
        let buildx = dir.join("buildx");
        fs::create_dir_all(dir.join("home/.docker/stale")).unwrap();
        fs::write(&buildx, "#!/bin/sh\n").unwrap();
        prepare_home(&dir.join("home"), "unix:///tmp/hfc.x/docker.sock", &buildx).unwrap();
        let docker = dir.join("home/.docker");
        assert!(!docker.join("stale").exists());
        assert!(docker.join("cli-plugins/docker-buildx").is_file());
        assert_eq!(
            fs::read_to_string(docker.join("config.json")).unwrap(),
            r#"{"auths":{"placeholder.invalid":{}}}"#
        );
        let meta = fs::read_to_string(
            docker
                .join("contexts/meta")
                .join(CONTEXT_DIGEST)
                .join("meta.json"),
        )
        .unwrap();
        let meta = json::parse(&meta).unwrap();
        assert_eq!(meta.str_or_empty("Name"), CONTEXT);
        let host = meta
            .get("Endpoints")
            .and_then(|e| e.get("docker"))
            .map(|d| d.str_or_empty("Host"));
        assert_eq!(host.as_deref(), Some("unix:///tmp/hfc.x/docker.sock"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_test_home_cannot_replace_the_callers_config() {
        let dir = std::env::temp_dir().join(format!("hafen-compose-link-{}", std::process::id()));
        let real = dir.join("real");
        let file = real.join(".docker/config.json");
        fs::create_dir_all(real.join(".docker")).unwrap();
        fs::write(&file, "keep").unwrap();
        let link = dir.join("home");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(prepare_home(&link, "unix:///tmp/hfc.x/docker.sock", &dir.join("buildx")).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn passes_no_docker_or_compose_variables() {
        let inherited = |key: &str| match key {
            "USER" => Some("dev".to_owned()),
            "LANG" => Some(String::new()),
            _ => Some("x".to_owned()),
        };
        let env = environment(
            Path::new("/h"),
            Path::new("/bin/pinned"),
            Path::new("/repo/target/compose/tmp"),
            "/usr/bin",
            &inherited,
        );
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["HOME", "DOCKER_CONTEXT", "PATH", "TMPDIR", "USER", "LC_ALL"]
        );
        assert!(env.contains(&("PATH".into(), "/bin/pinned:/usr/bin".into())));
        assert!(env.contains(&("DOCKER_CONTEXT".into(), CONTEXT.into())));
        assert!(env.contains(&("TMPDIR".into(), "/repo/target/compose/tmp".into())));
    }
}
