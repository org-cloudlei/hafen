//! The query of `POST /build` as Moby reads it (`newImageBuildOptions`), and the `BuildKit` solve
//! Moby's `builder-next` makes of it.

use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use hafen_buildkit::control::{CacheOptions, CacheOptionsEntry, Exporter, SolveRequest};
use serde::Deserialize;

use super::exporter::{self, IMAGE, MOBY};
use crate::images::Platform;
use crate::images::reference::Reference;
use crate::query::Query;
use crate::version::ApiVersion;

/// `version=2`: `BuildKit`'s output (`moby.buildkit.trace`); `1` (the default) is the classic
/// builder's text output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Classic,
    Buildkit,
}

/// The build argument that makes a build reproducible.
const SOURCE_DATE_EPOCH: &str = "SOURCE_DATE_EPOCH";

/// One `outputs` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct BuildOutput {
    #[serde(rename = "Type", default)]
    pub kind: String,
    #[serde(rename = "Attrs", default)]
    pub attrs: BTreeMap<String, String>,
}

/// A `--ulimit` (`ulimits`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Ulimit {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Hard", default)]
    hard: i64,
    #[serde(rename = "Soft", default)]
    soft: i64,
}

/// What failed in a request; Moby answers `400` for an invalid parameter and `500` for what it
/// does not classify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OptionsError {
    Invalid(String),
    Other(String),
}

/// A parsed `POST /build`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BuildOptions {
    pub output: Option<Output>,
    pub dockerfile: String,
    pub quiet: bool,
    pub no_cache: bool,
    pub pull: bool,
    pub network_mode: String,
    /// `t`, sanitized ([`exporter::sanitize_names`]).
    pub tags: Vec<Reference>,
    pub extra_hosts: Vec<String>,
    pub target: String,
    pub remote: String,
    pub session: String,
    pub build_id: String,
    pub platform: String,
    pub outputs: Vec<BuildOutput>,
    pub shm_size: i64,
    ulimits: Vec<Ulimit>,
    pub build_args: BTreeMap<String, Option<String>>,
    pub labels: BTreeMap<String, String>,
    pub cache_from: Vec<String>,
}

impl BuildOptions {
    /// `version=1` (the default) or `2`.
    pub(crate) fn output(&self) -> Output {
        self.output.unwrap_or(Output::Classic)
    }

    /// Parses the query as Moby does for API `version`. Tags are sanitized here too (Moby's
    /// build backend does it before building, an error is a `500` there).
    pub(crate) fn parse(query: &Query, version: ApiVersion) -> Result<Self, OptionsError> {
        let invalid = OptionsError::Invalid;
        let value = |name: &str| query.get(name).unwrap_or_default().to_owned();
        let all = |name: &str| -> Vec<String> {
            query
                .pairs()
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .collect()
        };
        if query.pairs().iter().any(|(n, _)| n == "securityopt") {
            return Err(invalid(
                "security options are not supported on linux".to_owned(),
            ));
        }
        let mut options = Self {
            dockerfile: value("dockerfile"),
            quiet: query.bool("q"),
            no_cache: query.bool("nocache"),
            pull: query.bool("pull"),
            network_mode: value("networkmode"),
            extra_hosts: all("extrahosts"),
            target: value("target"),
            remote: value("remote"),
            session: value("session"),
            build_id: value("buildid"),
            ..Self::default()
        };
        if version >= ApiVersion::new(1, 32) {
            options.platform = value("platform");
        }
        if version >= ApiVersion::new(1, 40)
            && let Some(outputs) = query.get("outputs").filter(|o| !o.is_empty())
        {
            options.outputs = serde_json::from_str(outputs)
                .map_err(|error| invalid(format!("invalid outputs specified: {error}")))?;
        }
        if let Some(size) = query.get("shmsize").filter(|s| !s.is_empty()) {
            options.shm_size = size.parse().map_err(|_| {
                OptionsError::Other(format!(
                    "strconv.ParseInt: parsing \"{size}\": invalid syntax"
                ))
            })?;
        }
        if let Some(isolation) = query.get("isolation").filter(|i| !i.is_empty())
            && !isolation.eq_ignore_ascii_case("default")
        {
            return Err(invalid(format!("unsupported isolation: \"{isolation}\"")));
        }
        if let Some(ulimits) = query.get("ulimits").filter(|u| !u.is_empty()) {
            options.ulimits = serde_json::from_str(ulimits)
                .map_err(|error| invalid(format!("error reading ulimit settings: {error}")))?;
        }
        if let Some(args) = query.get("buildargs").filter(|a| !a.is_empty()) {
            options.build_args = serde_json::from_str(args)
                .map_err(|error| invalid(format!("error reading build args: {error}")))?;
        }
        if let Some(labels) = query.get("labels").filter(|l| !l.is_empty()) {
            options.labels = serde_json::from_str(labels)
                .map_err(|error| invalid(format!("error reading labels: {error}")))?;
        }
        if let Some(cache_from) = query.get("cachefrom").filter(|c| !c.is_empty()) {
            options.cache_from = serde_json::from_str(cache_from)
                .map_err(|error| invalid(format!("error reading cache-from: {error}")))?;
        }
        options.output = match query.get("version").unwrap_or_default() {
            "" => None,
            "1" => Some(Output::Classic),
            "2" => Some(Output::Buildkit),
            other => return Err(invalid(format!("invalid version \"{other}\""))),
        };
        if query.bool("squash") {
            return Err(invalid(
                "squash is only supported with experimental mode".to_owned(),
            ));
        }
        options.tags = exporter::sanitize_names(all("t").iter().map(String::as_str))
            .map_err(OptionsError::Other)?;
        Ok(options)
    }

    /// The solve Moby's `builder-next` makes of the request (`Builder.Build`): the Dockerfile
    /// frontend with the context at `context` (`None`: the client's session has it), the
    /// exporter (`moby`, already turned into `image`, unless `outputs` asks for another or
    /// none), inline cache export on `BUILDKIT_INLINE_CACHE`. Errors are Moby's.
    pub(crate) fn solve(
        &self,
        reference: String,
        session: String,
        context: Option<String>,
    ) -> Result<SolveRequest, OptionsError> {
        if self.outputs.len() > 1 {
            return Err(OptionsError::Other(
                "multiple outputs not supported".to_owned(),
            ));
        }
        let attrs = self.frontend_attrs(context)?;
        let (mut kind, mut exporter_attrs) = match self.outputs.first() {
            None => (MOBY.to_owned(), BTreeMap::new()),
            Some(output) if output.kind == "cacheonly" => (String::new(), BTreeMap::new()),
            Some(output) => (output.kind.clone(), output.attrs.clone()),
        };
        if (kind == IMAGE || kind == MOBY) && !self.tags.is_empty() {
            let names = self
                .tags
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            exporter_attrs.insert("name".to_owned(), names.join(","));
        }
        if kind == MOBY {
            exporter::moby_attrs(&mut exporter_attrs).map_err(OptionsError::Other)?;
            IMAGE.clone_into(&mut kind);
        }
        let exporters = if kind.is_empty() {
            Vec::new()
        } else {
            vec![Exporter {
                r#type: kind,
                attrs: exporter_attrs.into_iter().collect(),
            }]
        };

        let mut cache = CacheOptions::default();
        if let Some(Some(inline)) = self.build_args.get("BUILDKIT_INLINE_CACHE")
            && parse_bool(inline) == Some(true)
        {
            cache.exports.push(CacheOptionsEntry {
                r#type: "inline".to_owned(),
                ..CacheOptionsEntry::default()
            });
        }
        let entitlements = if self.network_mode == "host" {
            vec!["network.host".to_owned()]
        } else {
            Vec::new()
        };
        Ok(SolveRequest {
            r#ref: reference,
            exporters,
            frontend: "dockerfile.v0".to_owned(),
            frontend_attrs: attrs,
            session,
            cache: Some(cache),
            entitlements,
            ..SolveRequest::default()
        })
    }

    /// Moby runs `version=1` in its classic builder, which commits every image at the time of
    /// the build. `BuildKit` gives an image without new layers the base image's time instead,
    /// and one `FROM scratch` none. So a `version=1` build gets `SOURCE_DATE_EPOCH` = `now`,
    /// unless it sets it itself: the frontend then dates the image and its new history entries
    /// `now`. Layers and their cache keys do not depend on it, and the base image's history
    /// keeps its times. (A Dockerfile that declares `ARG SOURCE_DATE_EPOCH` sees the value.)
    pub(crate) fn classic_created(&self, request: &mut SolveRequest, now: SystemTime) {
        if self.output() != Output::Classic || self.build_args.contains_key(SOURCE_DATE_EPOCH) {
            return;
        }
        let Ok(since) = now.duration_since(UNIX_EPOCH) else {
            return;
        };
        request
            .frontend_attrs
            .entry(format!("build-arg:{SOURCE_DATE_EPOCH}"))
            .or_insert_with(|| since.as_secs().to_string());
    }

    /// The Dockerfile frontend's attributes (`Builder.Build`); `context` is the build context's
    /// URL, if it does not come from the client's session.
    fn frontend_attrs(
        &self,
        context: Option<String>,
    ) -> Result<HashMap<String, String>, OptionsError> {
        let mut attrs = HashMap::new();
        if !self.target.is_empty() {
            attrs.insert("target".to_owned(), self.target.clone());
        }
        if !self.dockerfile.is_empty() && self.dockerfile != "." {
            attrs.insert("filename".to_owned(), self.dockerfile.clone());
        }
        if let Some(context) = context {
            attrs.insert("context".to_owned(), context);
        }
        attrs.insert("cache-from".to_owned(), self.cache_from.join(","));
        for (name, value) in &self.build_args {
            if let Some(value) = value {
                attrs.insert(format!("build-arg:{name}"), value.clone());
            }
        }
        for (name, value) in &self.labels {
            attrs.insert(format!("label:{name}"), value.clone());
        }
        if self.no_cache {
            attrs.insert("no-cache".to_owned(), String::new());
        }
        // Moby's classic builder uses PullOptionPreferLocal for FROM without --pull.
        // BuildKit's default mode checks the registry first, which can resolve a different
        // image from the one already tagged in the engine (including offline test images).
        let resolve = match (self.pull, self.output()) {
            (true, _) => "pull",
            (false, Output::Classic) => "local",
            (false, Output::Buildkit) => "default",
        };
        attrs.insert("image-resolve-mode".to_owned(), resolve.to_owned());
        if !self.platform.is_empty() {
            Platform::parse(&self.platform)
                .map_err(|error| OptionsError::Invalid(error.to_string()))?;
            attrs.insert("platform".to_owned(), self.platform.clone());
        }
        match self.network_mode.as_str() {
            "host" | "none" => {
                attrs.insert("force-network-mode".to_owned(), self.network_mode.clone());
            }
            "" | "default" => {}
            other => {
                return Err(OptionsError::Other(format!(
                    "network mode \"{other}\" not supported by buildkit"
                )));
            }
        }
        attrs.insert("add-hosts".to_owned(), extra_hosts(&self.extra_hosts)?);
        if self.shm_size > 0 {
            attrs.insert("shm-size".to_owned(), self.shm_size.to_string());
        }
        if !self.ulimits.is_empty() {
            let ulimits = self
                .ulimits
                .iter()
                .map(|u| format!("{}={}:{}", u.name, u.soft, u.hard))
                .collect::<Vec<_>>();
            attrs.insert("ulimit".to_owned(), ulimits.join(","));
        }

        Ok(attrs)
    }

    /// Whether the solve exports an image (whose ID the response reports).
    pub(crate) fn exports_image(&self) -> bool {
        self.outputs
            .first()
            .is_none_or(|output| output.kind == IMAGE || output.kind == MOBY)
    }
}

/// `--add-host` entries as `BuildKit` takes them (`host=ip,…`). Moby replaces `host-gateway` with
/// its configured gateway addresses; Hafen has none for builds, so it fails as Moby does
/// without them.
fn extra_hosts(hosts: &[String]) -> Result<String, OptionsError> {
    let mut out = Vec::with_capacity(hosts.len());
    for entry in hosts {
        match entry.split_once(':') {
            Some((host, ip)) if !host.is_empty() && !ip.is_empty() => {
                if ip == "host-gateway" {
                    return Err(OptionsError::Other(
                        "unable to derive the IP value for host-gateway".to_owned(),
                    ));
                }
                out.push(format!("{host}={ip}"));
            }
            _ => return Err(OptionsError::Other(format!("invalid host {entry}"))),
        }
    }
    Ok(out.join(","))
}

/// Go's `strconv.ParseBool`.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}
