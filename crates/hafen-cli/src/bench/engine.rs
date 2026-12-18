//! Which container engines are installed and reachable.
//!
//! Every engine is reached through its Docker Engine API endpoint. Candidates come from two
//! sources: Docker CLI contexts (`~/.docker/contexts/meta/*/meta.json`) and well-known socket
//! paths. Resolution is pure (inputs: contexts, existing files) and unit-tested; only
//! [`load_contexts`] and the reachability probe touch the system.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// An engine the harness knows by name.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KnownEngine {
    /// Stable id used on the command line and in results.
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    /// Docker context names this engine registers.
    pub(crate) contexts: &'static [&'static str],
    /// Socket paths relative to the home directory (`~`) or to `$TMPDIR` (`$TMPDIR/…`).
    pub(crate) sockets: &'static [&'static str],
}

/// Engines `hafen bench` looks for, in the order they run. Hafen comes first: it is the
/// baseline of `hafen bench versus`. For comparisons, pass an isolated test daemon explicitly
/// (`--engine hafen=unix:///tmp/…/docker.sock`, see `bench/engine-compare.sh`).
pub(crate) const KNOWN_ENGINES: &[KnownEngine] = &[
    KnownEngine {
        id: "hafen",
        name: "Hafen",
        contexts: &["hafen"],
        sockets: &[".hafen/run/docker.sock"],
    },
    KnownEngine {
        id: "docker-desktop",
        name: "Docker Desktop",
        contexts: &["desktop-linux"],
        sockets: &[".docker/run/docker.sock"],
    },
    KnownEngine {
        id: "orbstack",
        name: "OrbStack",
        contexts: &["orbstack"],
        sockets: &[".orbstack/run/docker.sock"],
    },
    KnownEngine {
        id: "kiri",
        name: "Kiri",
        contexts: &["kiri"],
        sockets: &[".kiri/run/docker.sock"],
    },
    KnownEngine {
        id: "colima",
        name: "Colima",
        contexts: &["colima"],
        sockets: &[
            ".colima/default/docker.sock",
            ".config/colima/default/docker.sock",
        ],
    },
    KnownEngine {
        id: "podman",
        name: "Podman",
        contexts: &["podman"],
        sockets: &[
            "$TMPDIR/podman/podman-machine-default-api.sock",
            ".local/share/containers/podman/machine/podman.sock",
        ],
    },
];

/// A Docker CLI context (only the fields the harness needs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DockerContext {
    pub(crate) name: String,
    /// Docker endpoint, e.g. `unix:///Users/me/.orbstack/run/docker.sock`.
    pub(crate) host: String,
}

/// Parses a context's `meta.json`.
pub(crate) fn parse_context_meta(json: &str) -> Result<DockerContext, serde_json::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Meta {
        name: String,
        #[serde(default)]
        endpoints: BTreeMap<String, Endpoint>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Endpoint {
        #[serde(default)]
        host: String,
    }
    let meta: Meta = serde_json::from_str(json)?;
    let host = meta
        .endpoints
        .get("docker")
        .map_or_else(String::new, |e| e.host.clone());
    Ok(DockerContext {
        name: meta.name,
        host,
    })
}

/// Reads all Docker CLI contexts from `$DOCKER_CONFIG` or `~/.docker`. Unreadable entries are
/// ignored: a broken context must not stop the benchmark of the other engines.
pub(crate) fn load_contexts(home: &Path) -> Vec<DockerContext> {
    let config = std::env::var_os("DOCKER_CONFIG")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".docker"), PathBuf::from);
    let Ok(entries) = std::fs::read_dir(config.join("contexts").join("meta")) else {
        return Vec::new();
    };
    let mut contexts: Vec<DockerContext> = entries
        .filter_map(Result::ok)
        .filter_map(|e| std::fs::read_to_string(e.path().join("meta.json")).ok())
        .filter_map(|json| parse_context_meta(&json).ok())
        .collect();
    contexts.sort_by(|a, b| a.name.cmp(&b.name));
    contexts
}

/// Where an engine's endpoint came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub(crate) enum Source {
    /// A Docker CLI context of that name.
    Context(String),
    /// A well-known socket path.
    Socket,
    /// Given explicitly on the command line.
    Explicit,
}

/// An engine to benchmark, before checking whether it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) id: String,
    pub(crate) name: String,
    /// Docker endpoint (`unix://…`), if one was found.
    pub(crate) endpoint: Option<String>,
    pub(crate) source: Option<Source>,
}

impl Candidate {
    /// The Unix socket path behind `endpoint`, or why the endpoint is unusable.
    pub(crate) fn socket(&self) -> Result<PathBuf, String> {
        let endpoint = self
            .endpoint
            .as_deref()
            .ok_or_else(|| "not installed (no Docker context or socket found)".to_owned())?;
        unix_socket(endpoint)
    }
}

/// Extracts the path from a `unix://` endpoint. Other schemes (`tcp://`, `ssh://`) are not
/// supported: every engine on the Mac exposes a Unix socket.
pub(crate) fn unix_socket(endpoint: &str) -> Result<PathBuf, String> {
    match endpoint.strip_prefix("unix://") {
        Some(path) if path.starts_with('/') => Ok(PathBuf::from(path)),
        Some(_) => Err(format!("`{endpoint}` is not an absolute unix:// endpoint")),
        None => Err(format!(
            "unsupported endpoint `{endpoint}` (only unix:// is supported)"
        )),
    }
}

/// Expands a [`KnownEngine::sockets`] entry.
fn expand_socket(pattern: &str, home: &Path, tmpdir: Option<&Path>) -> Option<PathBuf> {
    match pattern.strip_prefix("$TMPDIR/") {
        Some(rest) => tmpdir.map(|t| t.join(rest)),
        None => Some(home.join(pattern)),
    }
}

/// Resolves a known engine: a matching Docker context wins, then the first existing socket.
pub(crate) fn resolve_known(
    engine: &KnownEngine,
    contexts: &[DockerContext],
    home: &Path,
    tmpdir: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Candidate {
    let from_context = engine.contexts.iter().find_map(|name| {
        contexts
            .iter()
            .find(|c| c.name == *name && !c.host.is_empty())
            .map(|c| (c.host.clone(), Source::Context(c.name.clone())))
    });
    let from_socket = || {
        engine
            .sockets
            .iter()
            .filter_map(|s| expand_socket(s, home, tmpdir))
            .find(|p| exists(p))
            .map(|p| (format!("unix://{}", p.display()), Source::Socket))
    };
    let found = from_context.or_else(from_socket);
    Candidate {
        id: engine.id.to_owned(),
        name: engine.name.to_owned(),
        endpoint: found.as_ref().map(|(e, _)| e.clone()),
        source: found.map(|(_, s)| s),
    }
}

/// Resolves an `--engine` argument:
///
/// - a known engine id (`orbstack`),
/// - `context:<name>` for any Docker context,
/// - `unix:///path/to/docker.sock`, optionally named: `name=unix:///…`.
pub(crate) fn resolve_spec(
    spec: &str,
    contexts: &[DockerContext],
    home: &Path,
    tmpdir: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Candidate, String> {
    if let Some(known) = KNOWN_ENGINES.iter().find(|e| e.id == spec) {
        return Ok(resolve_known(known, contexts, home, tmpdir, exists));
    }
    if let Some(name) = spec.strip_prefix("context:") {
        let context = contexts
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| format!("no Docker context named `{name}`"))?;
        return Ok(Candidate {
            id: format!("context:{name}"),
            name: name.to_owned(),
            endpoint: Some(context.host.clone()),
            source: Some(Source::Context(name.to_owned())),
        });
    }
    let (id, endpoint) = match spec.split_once('=') {
        Some((id, endpoint)) if !id.is_empty() => (id, endpoint),
        _ => (spec, spec),
    };
    if endpoint.contains("://") {
        unix_socket(endpoint)?;
        return Ok(Candidate {
            id: id.to_owned(),
            name: id.to_owned(),
            endpoint: Some(endpoint.to_owned()),
            source: Some(Source::Explicit),
        });
    }
    let known: Vec<&str> = KNOWN_ENGINES.iter().map(|e| e.id).collect();
    Err(format!(
        "unknown engine `{spec}`; expected one of {}, `context:<name>` or `unix:///path`",
        known.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";

    fn ctx(name: &str, host: &str) -> DockerContext {
        DockerContext {
            name: name.into(),
            host: host.into(),
        }
    }

    fn known(id: &str) -> &'static KnownEngine {
        KNOWN_ENGINES
            .iter()
            .find(|e| e.id == id)
            .expect("known engine")
    }

    fn none_exist(_: &Path) -> bool {
        false
    }

    #[test]
    fn parses_context_meta() {
        let json = r#"{"Name":"orbstack","Metadata":{"Description":"OrbStack"},
            "Endpoints":{"docker":{"Host":"unix:///Users/me/.orbstack/run/docker.sock",
            "SkipTLSVerify":false}}}"#;
        assert_eq!(
            parse_context_meta(json).expect("valid"),
            ctx("orbstack", "unix:///Users/me/.orbstack/run/docker.sock")
        );
        let no_endpoint = r#"{"Name":"empty","Metadata":{}}"#;
        assert_eq!(
            parse_context_meta(no_endpoint).expect("valid"),
            ctx("empty", "")
        );
        assert!(parse_context_meta("{}").is_err());
    }

    #[test]
    fn context_wins_over_socket() {
        let contexts = [ctx("orbstack", "unix:///custom/docker.sock")];
        let c = resolve_known(known("orbstack"), &contexts, Path::new(HOME), None, &|_| {
            true
        });
        assert_eq!(c.endpoint.as_deref(), Some("unix:///custom/docker.sock"));
        assert_eq!(c.source, Some(Source::Context("orbstack".into())));
    }

    #[test]
    fn falls_back_to_first_existing_socket() {
        let exists = |p: &Path| p == Path::new("/Users/me/.config/colima/default/docker.sock");
        let c = resolve_known(known("colima"), &[], Path::new(HOME), None, &exists);
        assert_eq!(
            c.endpoint.as_deref(),
            Some("unix:///Users/me/.config/colima/default/docker.sock")
        );
        assert_eq!(c.source, Some(Source::Socket));
    }

    #[test]
    fn expands_tmpdir_sockets() {
        let tmp = Path::new("/var/folders/xy/T");
        let exists = |p: &Path| p == tmp.join("podman/podman-machine-default-api.sock");
        let c = resolve_known(known("podman"), &[], Path::new(HOME), Some(tmp), &exists);
        assert_eq!(
            c.endpoint.as_deref(),
            Some("unix:///var/folders/xy/T/podman/podman-machine-default-api.sock")
        );
        // Without $TMPDIR the pattern is skipped, not resolved against `/`.
        let c = resolve_known(known("podman"), &[], Path::new(HOME), None, &exists);
        assert_eq!(c.endpoint, None);
    }

    #[test]
    fn missing_engine_has_no_endpoint() {
        let c = resolve_known(
            known("docker-desktop"),
            &[],
            Path::new(HOME),
            None,
            &none_exist,
        );
        assert_eq!(c.endpoint, None);
        assert!(c.socket().unwrap_err().contains("not installed"));
    }

    #[test]
    fn resolves_specs() {
        let contexts = [ctx("lab", "unix:///srv/lab.sock")];
        let home = Path::new(HOME);
        let r = |s: &str| resolve_spec(s, &contexts, home, None, &none_exist);

        assert_eq!(r("orbstack").expect("known").id, "orbstack");

        let c = r("context:lab").expect("context");
        assert_eq!(
            (c.id.as_str(), c.endpoint.as_deref()),
            ("context:lab", Some("unix:///srv/lab.sock"))
        );
        assert!(r("context:nope").is_err());

        let c = r("unix:///tmp/d.sock").expect("socket");
        assert_eq!(c.id, "unix:///tmp/d.sock");
        assert_eq!(c.source, Some(Source::Explicit));

        let c = r("mine=unix:///tmp/d.sock").expect("named socket");
        assert_eq!(
            (c.id.as_str(), c.endpoint.as_deref()),
            ("mine", Some("unix:///tmp/d.sock"))
        );

        assert!(
            r("tcp://127.0.0.1:2375")
                .unwrap_err()
                .contains("only unix://")
        );
        assert!(r("dockerdesktop").unwrap_err().contains("unknown engine"));
    }

    #[test]
    fn unix_socket_paths() {
        assert_eq!(
            unix_socket("unix:///var/run/docker.sock"),
            Ok(PathBuf::from("/var/run/docker.sock"))
        );
        assert!(unix_socket("unix://relative.sock").is_err());
        assert!(unix_socket("ssh://host").is_err());
    }
}
