//! A container's mounts as Docker parses and validates them (`volume/mounts/linux_parser.go` in
//! Moby): `HostConfig.Binds` (`-v`), `HostConfig.Mounts` (`--mount`), `HostConfig.Tmpfs`
//! (`--tmpfs`) and `HostConfig.VolumesFrom`, with Moby's error messages; the mount points
//! `docker inspect` shows; and the OCI mounts they become.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::runtime::SubpathMount;
use crate::serde_util::null_default;

/// The driver of every volume Hafen creates.
pub const LOCAL_DRIVER: &str = "local";

/// Propagation of bind mounts that set none.
const DEFAULT_PROPAGATION: &str = "rprivate";

const PROPAGATIONS: [&str; 6] = [
    "private", "rprivate", "shared", "rshared", "slave", "rslave",
];

/// The kind of a mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountType {
    Bind,
    Volume,
    Tmpfs,
}

impl MountType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bind => "bind",
            Self::Volume => "volume",
            Self::Tmpfs => "tmpfs",
        }
    }
}

/// What a mount is backed by in the guest, once resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backing {
    /// Not resolved yet.
    Unresolved,
    /// A directory or file in the guest: a shared host path, or a volume's directory.
    Path(String),
    /// A file system mounted for the container (a `local` volume with `type`/`device`/`o`).
    Mount {
        kind: String,
        device: String,
        options: Vec<String>,
    },
}

/// One mount of a container: Docker's `MountPoint` plus what Hafen needs to mount it (also kept
/// in the state database with its container).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Moby's MountPoint and mount options, whose flags are independent"
)]
pub struct MountPoint {
    pub kind: MountType,
    /// Volume name; empty for other kinds.
    pub name: String,
    /// Bind: the host path, cleaned. Volume: its directory in the guest.
    pub source: String,
    pub destination: String,
    /// Volume driver; empty for other kinds.
    pub driver: String,
    /// The mode as given in `-v` (`ro`, `z`, …); `z` for `local` volumes that set none.
    pub mode: String,
    pub rw: bool,
    pub propagation: String,
    /// A volume the client named (`Spec.Source` in Moby). Anonymous volumes are removed with
    /// the container (`docker rm -v`, `--rm`), named ones never.
    pub named: bool,
    /// Copy the image's content into an empty volume.
    pub copy_data: bool,
    /// `bind` instead of `rbind`.
    pub non_recursive: bool,
    /// Bind: create a missing host directory (`-v`); `--mount` fails instead.
    pub create_source: bool,
    /// Volume: the subdirectory to mount.
    pub subpath: String,
    /// Volume: driver options and labels for a volume this mount creates.
    pub driver_options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    /// Tmpfs: mount options (`size=64m,mode=1777`).
    pub tmpfs_options: String,
    /// Shown in `Mounts` of inspect (every kind except `--tmpfs`).
    pub shown: bool,
    pub backing: Backing,
}

impl MountPoint {
    fn new(kind: MountType, destination: &str) -> Self {
        Self {
            kind,
            name: String::new(),
            source: String::new(),
            destination: clean(destination),
            driver: String::new(),
            mode: String::new(),
            rw: true,
            propagation: String::new(),
            named: false,
            copy_data: false,
            non_recursive: false,
            create_source: false,
            subpath: String::new(),
            driver_options: BTreeMap::new(),
            labels: BTreeMap::new(),
            tmpfs_options: String::new(),
            shown: true,
            backing: Backing::Unresolved,
        }
    }

    /// An anonymous volume for a path in `Config.Volumes` (the image's `VOLUME`s and `-v /path`).
    #[must_use]
    pub fn anonymous(destination: &str, driver: &str) -> Self {
        Self {
            driver: driver.to_owned(),
            copy_data: true,
            ..Self::new(MountType::Volume, destination)
        }
    }

    /// The mount point as `docker inspect` and `docker ps` show it (`types.MountPoint`).
    #[must_use]
    pub fn api(&self) -> Value {
        let mut view = json!({
            "Type": self.kind.as_str(),
            "Source": self.source,
            "Destination": self.destination,
            "Mode": self.mode,
            "RW": self.rw,
            "Propagation": self.propagation,
        });
        if !self.name.is_empty() {
            view["Name"] = json!(self.name);
        }
        if !self.driver.is_empty() {
            view["Driver"] = json!(self.driver);
        }
        view
    }

    /// A volume mount with a subpath whose volume is a guest directory: the guest mounts the
    /// subpath, resolved inside the volume, before the container starts
    /// ([`VolumeRuntime::mount_subpaths`](super::runtime::VolumeRuntime::mount_subpaths)).
    /// Returns the volume's directory.
    #[must_use]
    pub fn subpath_base(&self) -> Option<&str> {
        match &self.backing {
            Backing::Path(base) if self.kind == MountType::Volume && !self.subpath.is_empty() => {
                Some(base)
            }
            _ => None,
        }
    }

    /// The OCI mount (`daemon/oci_linux.go`'s `WithMounts`) of mount `index` of container `id`.
    fn oci(&self, id: &str, index: u32) -> Value {
        if self.kind == MountType::Tmpfs {
            let mut options = vec![
                "noexec".to_owned(),
                "nosuid".to_owned(),
                "nodev".to_owned(),
                DEFAULT_PROPAGATION.to_owned(),
            ];
            options.extend(
                self.tmpfs_options
                    .split(',')
                    .filter(|o| !o.is_empty())
                    .map(str::to_owned),
            );
            return json!({
                "destination": self.destination,
                "type": "tmpfs",
                "source": "tmpfs",
                "options": merge_tmpfs_options(&options),
            });
        }
        if let Backing::Mount {
            kind,
            device,
            options,
        } = &self.backing
        {
            let mut options = options.clone();
            if !self.rw {
                options.push("ro".to_owned());
            }
            return json!({
                "destination": self.destination,
                "type": kind,
                "source": device,
                "options": options,
            });
        }
        let source = match &self.backing {
            // Never the joined path: links inside the volume could lead out of it.
            _ if self.subpath_base().is_some() => hafen_guest_api::subpath_mount_point(id, index),
            Backing::Path(path) => path.clone(),
            _ => self.source.clone(),
        };
        let mut options = vec![if self.non_recursive { "bind" } else { "rbind" }.to_owned()];
        if !self.rw {
            options.push("ro".to_owned());
        }
        if !self.propagation.is_empty() {
            options.push(self.propagation.clone());
        }
        json!({
            "destination": self.destination,
            "type": "bind",
            "source": source,
            "options": options,
        })
    }
}

/// `path.Clean` for absolute Unix paths.
#[must_use]
pub fn clean(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                // Above the root stays the root; a relative path keeps its `..`.
                _ if path.starts_with('/') => {}
                _ => parts.push(".."),
            },
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if path.starts_with('/') {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

fn invalid_spec(raw: &str) -> String {
    format!("invalid volume specification: '{raw}'")
}

fn invalid_mode(mode: &str) -> String {
    format!("invalid mode: {mode}")
}

/// Whether `mode` is a valid `-v` mode: comma-separated, at most one of each kind.
fn valid_mode(mode: &str) -> bool {
    if mode.is_empty() {
        return true;
    }
    let mut counts = [0_u8; 5];
    for option in mode.split(',') {
        let kind = match option {
            "rw" | "ro" => 0,
            "z" | "Z" => 1,
            o if PROPAGATIONS.contains(&o) => 2,
            "nocopy" => 3,
            "consistent" | "cached" | "delegated" => 4,
            _ => return false,
        };
        counts[kind] += 1;
    }
    counts.iter().all(|&count| count <= 1)
}

fn mode_options(mode: &str) -> impl Iterator<Item = &str> {
    mode.split(',').filter(|o| !o.is_empty())
}

fn propagation_of(mode: &str) -> Option<&str> {
    mode_options(mode).find(|o| PROPAGATIONS.contains(o))
}

/// `mount.Mount`: one entry of `HostConfig.Mounts`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MountSpec {
    #[serde(default, deserialize_with = "null_default")]
    r#type: String,
    #[serde(default, deserialize_with = "null_default")]
    source: String,
    #[serde(default, deserialize_with = "null_default")]
    target: String,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    bind_options: Option<BindOptions>,
    #[serde(default)]
    volume_options: Option<VolumeOptions>,
    #[serde(default)]
    tmpfs_options: Option<TmpfsOptions>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the Moby type, whose flags are separate JSON fields"
)]
struct BindOptions {
    #[serde(default, deserialize_with = "null_default")]
    propagation: String,
    #[serde(default)]
    non_recursive: bool,
    #[serde(default)]
    create_mountpoint: bool,
    #[serde(default)]
    read_only_non_recursive: bool,
    #[serde(default)]
    read_only_force_recursive: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VolumeOptions {
    #[serde(default)]
    no_copy: bool,
    #[serde(default, deserialize_with = "null_default")]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    driver_config: Option<DriverConfig>,
    #[serde(default, deserialize_with = "null_default")]
    subpath: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DriverConfig {
    #[serde(default, deserialize_with = "null_default")]
    name: String,
    #[serde(default, deserialize_with = "null_default")]
    options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TmpfsOptions {
    #[serde(default)]
    size_bytes: i64,
    #[serde(default)]
    mode: u32,
    #[serde(default, deserialize_with = "null_default")]
    options: Vec<Vec<String>>,
}

/// `field X must not be empty` and friends, as `invalid mount config for type "…": …`.
fn config_error(kind: &str, message: &str) -> String {
    format!("invalid mount config for type \"{kind}\": {message}")
}

/// Checks a mount (`validateMountConfigImpl`, without the bind source's existence, which only
/// the host can tell) and turns it into a mount point.
fn from_spec(spec: &MountSpec) -> Result<MountPoint, String> {
    let kind = spec.r#type.as_str();
    if spec.target.is_empty() {
        return Err(config_error(kind, "field Target must not be empty"));
    }
    check_destination(&spec.target).map_err(|message| config_error(kind, &message))?;
    let mut point = match kind {
        "bind" => bind_point(spec),
        "volume" => volume_point(spec),
        "tmpfs" => tmpfs_point(spec),
        "npipe" | "cluster" | "image" => {
            Err(format!("mounts of type {kind} are not supported by Hafen"))
        }
        _ => Err("mount type unknown".to_owned()),
    }
    .map_err(|message| config_error(kind, &message))?;
    point.rw = !spec.read_only;
    Ok(point)
}

fn bind_point(spec: &MountSpec) -> Result<MountPoint, String> {
    if spec.source.is_empty() {
        return Err("field Source must not be empty".to_owned());
    }
    let options = spec.bind_options.clone().unwrap_or_default();
    if !options.propagation.is_empty() && !PROPAGATIONS.contains(&options.propagation.as_str()) {
        return Err(format!("invalid propagation mode: {}", options.propagation));
    }
    if spec.volume_options.is_some() {
        return Err("field VolumeOptions must not be specified".to_owned());
    }
    if spec.tmpfs_options.is_some() {
        return Err("field TmpfsOptions must not be specified".to_owned());
    }
    if options.read_only_non_recursive && !spec.read_only {
        return Err("must not set ReadOnlyNonRecursive when ReadOnly is false".to_owned());
    }
    if options.read_only_force_recursive && !spec.read_only {
        return Err("must not set ReadOnlyForceRecursive when ReadOnly is false".to_owned());
    }
    if !spec.source.starts_with('/') {
        return Err(format!(
            "invalid mount path: '{}' mount path must be absolute",
            spec.source
        ));
    }
    let mut point = MountPoint::new(MountType::Bind, &spec.target);
    point.source = clean(&spec.source);
    point.propagation = if options.propagation.is_empty() {
        DEFAULT_PROPAGATION.to_owned()
    } else {
        options.propagation
    };
    point.non_recursive = options.non_recursive;
    point.create_source = options.create_mountpoint;
    Ok(point)
}

fn volume_point(spec: &MountSpec) -> Result<MountPoint, String> {
    if spec.bind_options.is_some() {
        return Err("field BindOptions must not be specified".to_owned());
    }
    let anonymous = spec.source.is_empty();
    let options = spec.volume_options.clone().unwrap_or_default();
    let subpath = if options.subpath.is_empty() {
        String::new()
    } else {
        clean(&options.subpath)
    };
    if !subpath.is_empty() {
        if anonymous {
            return Err("must not set Subpath when using anonymous volumes".to_owned());
        }
        if options.subpath.starts_with('/') || subpath == ".." || subpath.starts_with("../") {
            return Err("subpath must be a relative path within the volume".to_owned());
        }
    }
    if spec.read_only && anonymous {
        return Err("must not set ReadOnly mode when using anonymous volumes".to_owned());
    }
    if spec.tmpfs_options.is_some() {
        return Err("field TmpfsOptions must not be specified".to_owned());
    }
    let mut point = MountPoint::new(MountType::Volume, &spec.target);
    point.name.clone_from(&spec.source);
    point.named = !anonymous;
    point.copy_data = !options.no_copy;
    point.subpath = subpath;
    point.labels = options.labels;
    if let Some(driver) = options.driver_config {
        point.driver = driver.name;
        point.driver_options = driver.options;
    }
    Ok(point)
}

fn tmpfs_point(spec: &MountSpec) -> Result<MountPoint, String> {
    if spec.bind_options.is_some() {
        return Err("field BindOptions must not be specified".to_owned());
    }
    if !spec.source.is_empty() {
        return Err("field Source must not be specified".to_owned());
    }
    let mut point = MountPoint::new(MountType::Tmpfs, &spec.target);
    point.tmpfs_options = tmpfs_options(spec.tmpfs_options.as_ref(), spec.read_only)?;
    Ok(point)
}

/// `ConvertTmpfsOptions`: size with the largest unit that divides it, mode in octal.
fn tmpfs_options(options: Option<&TmpfsOptions>, read_only: bool) -> Result<String, String> {
    let mut raw = Vec::new();
    if read_only {
        raw.push("ro".to_owned());
    }
    if let Some(options) = options {
        if options.size_bytes < 0 {
            return Err(format!("invalid tmpfs size: {}", options.size_bytes));
        }
        if options.size_bytes != 0 {
            let size = options.size_bytes;
            let (value, unit) = [("g", 1_i64 << 30), ("m", 1 << 20), ("k", 1 << 10)]
                .into_iter()
                .find(|&(_, divisor)| size % divisor == 0)
                .map_or((size, ""), |(unit, divisor)| (size / divisor, unit));
            raw.push(format!("size={value}{unit}"));
        }
        if options.mode != 0 {
            raw.push(format!("mode={:o}", options.mode));
        }
        for option in &options.options {
            match option.as_slice() {
                [flag] if flag == "exec" || flag == "noexec" => raw.push(flag.clone()),
                _ => return Err(format!("unsupported tmpfs option: {option:?}")),
            }
        }
    }
    Ok(raw.join(","))
}

/// `MergeTmpfsOptions`: later options win over earlier ones of the same kind; unknown data
/// options are an error.
fn merge_tmpfs_options(options: &[String]) -> Vec<String> {
    const FLAG_GROUPS: [&[&str]; 13] = [
        &["ro", "rw"],
        &["suid", "nosuid"],
        &["dev", "nodev"],
        &["exec", "noexec"],
        &["sync", "async"],
        &["mand", "nomand"],
        &["atime", "noatime"],
        &["diratime", "nodiratime"],
        &["relatime", "norelatime"],
        &["strictatime", "nostrictatime"],
        &["dirsync"],
        &[
            "private",
            "rprivate",
            "shared",
            "rshared",
            "slave",
            "rslave",
            "unbindable",
            "runbindable",
        ],
        &["remount"],
    ];
    let mut seen_flags = BTreeSet::new();
    let mut seen_data = BTreeSet::new();
    let mut merged = Vec::new();
    for option in options.iter().rev() {
        if option == "defaults" {
            continue;
        }
        if let Some(group) = FLAG_GROUPS
            .iter()
            .position(|group| group.contains(&option.as_str()))
        {
            if seen_flags.insert(group) {
                merged.push(option.clone());
            }
            continue;
        }
        let key = option.split('=').next().unwrap_or_default();
        if seen_data.insert(key.to_owned()) {
            merged.push(option.clone());
        }
    }
    merged.reverse();
    merged
}

/// The data options a tmpfs accepts (`size=…`, …), checked for `--tmpfs`.
fn check_tmpfs_data(options: &str) -> Result<(), String> {
    const DATA: [&str; 7] = [
        "size",
        "mode",
        "uid",
        "gid",
        "nr_inodes",
        "nr_blocks",
        "mpol",
    ];
    for option in options.split(',').filter(|o| !o.is_empty()) {
        if let Some((key, _)) = option.split_once('=')
            && !DATA.contains(&key)
        {
            return Err(format!("invalid tmpfs option [{key}]"));
        }
    }
    Ok(())
}

/// A container destination: absolute and not `/`.
fn check_destination(destination: &str) -> Result<(), String> {
    if clean(destination) == "/" {
        return Err("invalid specification: destination can't be '/'".to_owned());
    }
    if !destination.starts_with('/') {
        return Err(format!(
            "invalid mount path: '{destination}' mount path must be absolute"
        ));
    }
    Ok(())
}

/// Parses one `-v` entry (`ParseMountRaw`): `DEST`, `SOURCE:DEST` or `SOURCE:DEST:MODE`; an
/// absolute source is a bind mount, anything else names a volume.
pub fn parse_bind(raw: &str, volume_driver: &str) -> Result<MountPoint, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(invalid_spec(raw));
    }
    let (source, target, mode) = match parts.as_slice() {
        [target] => ("", *target, ""),
        [_, second] if valid_mode(second) => return Err(invalid_spec(raw)),
        [source, target] => (*source, *target, ""),
        [source, target, mode] => (*source, *target, *mode),
        _ => return Err(invalid_spec(raw)),
    };
    if !valid_mode(mode) {
        return Err(invalid_mode(mode));
    }
    let bind = source.starts_with('/');
    let mut spec = MountSpec {
        r#type: if bind { "bind" } else { "volume" }.to_owned(),
        source: source.to_owned(),
        target: target.to_owned(),
        read_only: mode_options(mode).any(|o| o == "ro"),
        ..MountSpec::default()
    };
    if !volume_driver.is_empty() && !bind {
        spec.volume_options = Some(VolumeOptions {
            driver_config: Some(DriverConfig {
                name: volume_driver.to_owned(),
                options: BTreeMap::new(),
            }),
            ..VolumeOptions::default()
        });
    }
    if mode_options(mode).any(|o| o == "nocopy") {
        spec.volume_options
            .get_or_insert_with(Default::default)
            .no_copy = true;
    }
    if let Some(propagation) = propagation_of(mode) {
        spec.bind_options = Some(BindOptions {
            propagation: propagation.to_owned(),
            ..BindOptions::default()
        });
    }
    let mut point = from_spec(&spec).map_err(|error| format!("{}: {error}", invalid_spec(raw)))?;
    mode.clone_into(&mut point.mode);
    // `-v` creates a missing host directory.
    point.create_source = bind;
    Ok(point)
}

/// Parses one `--volumes-from` entry: `CONTAINER[:ro|:rw]`. Returns the container and whether
/// its mounts stay writable.
pub fn parse_volumes_from(spec: &str) -> Result<(&str, bool), String> {
    if spec.is_empty() {
        return Err("volumes-from specification cannot be an empty string".to_owned());
    }
    let (container, mode) = spec.split_once(':').unwrap_or((spec, ""));
    if mode.is_empty() {
        return Ok((container, true));
    }
    if !valid_mode(mode)
        || propagation_of(mode).is_some()
        || mode_options(mode).any(|o| o == "nocopy")
    {
        return Err(invalid_mode(mode));
    }
    Ok((container, !mode_options(mode).any(|o| o == "ro")))
}

/// The mounts a create request asks for, checked: binds, mounts and tmpfs mounts, each
/// destination once. `--volumes-from` and the image's volumes come in later
/// ([`Volumes::attach`](super::Volumes::attach)).
pub fn parse(host: &crate::containers::config::HostConfig) -> Result<Vec<MountPoint>, String> {
    let volume_driver = host
        .extra
        .get("VolumeDriver")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut points: Vec<MountPoint> = Vec::new();
    let duplicate = |destination: &str| format!("Duplicate mount point: {destination}");
    for raw in &host.binds {
        let mut point = parse_bind(raw, volume_driver)?;
        if point.kind == MountType::Volume && point.driver.is_empty() {
            LOCAL_DRIVER.clone_into(&mut point.driver);
        }
        if point.kind == MountType::Volume && point.driver == LOCAL_DRIVER && point.mode.is_empty()
        {
            "z".clone_into(&mut point.mode);
        }
        if points.iter().any(|p| p.destination == point.destination) {
            return Err(duplicate(&point.destination));
        }
        points.push(point);
    }
    for raw in &host.mounts {
        let spec: MountSpec = serde_json::from_value(raw.clone())
            .map_err(|error| format!("invalid mount config: {error}"))?;
        let mut point = from_spec(&spec)?;
        if point.kind == MountType::Volume {
            if point.driver.is_empty() {
                LOCAL_DRIVER.clone_into(&mut point.driver);
            }
            if point.driver == LOCAL_DRIVER {
                "z".clone_into(&mut point.mode);
            }
        }
        if points.iter().any(|p| p.destination == point.destination) {
            return Err(duplicate(&spec.target));
        }
        points.push(point);
    }
    let tmpfs = match host.extra.get("Tmpfs") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(other) => return Err(format!("invalid Tmpfs: {other}")),
    };
    for (destination, options) in &tmpfs {
        check_destination(destination)?;
        let options = options.as_str().unwrap_or_default();
        check_tmpfs_data(options)?;
        let mut point = MountPoint::new(MountType::Tmpfs, destination);
        options.clone_into(&mut point.tmpfs_options);
        point.shown = false;
        if points.iter().any(|p| p.destination == point.destination) {
            return Err(duplicate(destination));
        }
        points.push(point);
    }
    Ok(points)
}

/// The volume subpaths among the mounts of container `points`, by their index there, for
/// [`VolumeRuntime::mount_subpaths`](super::runtime::VolumeRuntime::mount_subpaths).
///
/// Fails for a container created before Hafen resolved subpaths in the guest: its OCI spec
/// mounts the joined path, which links inside the volume could lead out of.
pub fn subpaths(points: &[MountPoint]) -> Result<Vec<SubpathMount>, String> {
    let mut subpaths = Vec::new();
    for (index, point) in points.iter().enumerate() {
        let Some(base) = point.subpath_base() else {
            continue;
        };
        if base != point.source {
            return Err(format!(
                "the volume subpath {} of {} was set up by an older Hafen that did not check it; \
                 recreate the container",
                point.subpath, point.destination
            ));
        }
        let index = u32::try_from(index).map_err(|_| "too many mounts".to_owned())?;
        subpaths.push(SubpathMount {
            index,
            base: base.to_owned(),
            subpath: point.subpath.clone(),
        });
    }
    Ok(subpaths)
}

/// Entries below `/proc` that may be mounted over (runc's `checkProcMount`; what `lxcfs`
/// emulates). The same list as youki's check in the guest, which also resolves a destination
/// through the image's links (`guest/rootfs/youki/proc-mount-check.patch`).
const VALID_PROC_MOUNTS: [&str; 10] = [
    "/proc/cpuinfo",
    "/proc/diskstats",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/swaps",
    "/proc/uptime",
    "/proc/loadavg",
    "/proc/slabinfo",
    "/proc/sys/kernel/ns_last_pid",
    "/proc/sys/crypto/fips_enabled",
];

/// runc's `checkProcMount` for the container's own mounts, which Moby runs when the container
/// starts: nothing may be mounted inside `/proc` but the entries `lxcfs` emulates, and only a
/// fresh `proc` file system on `/proc` itself (none of Docker's mount types is one). This sees
/// the destination as written; the guest's youki checks it again resolved inside the image, so
/// a link in the image cannot lead a mount into `/proc`.
pub fn check_proc(points: &[MountPoint]) -> Result<(), String> {
    for point in points {
        let destination = point.destination.as_str();
        if destination == "/proc" {
            return Err(format!(
                "{destination:?} cannot be mounted because it is not of type proc"
            ));
        }
        if destination.starts_with("/proc/") && !VALID_PROC_MOUNTS.contains(&destination) {
            return Err(format!(
                "{destination:?} cannot be mounted because it is inside /proc"
            ));
        }
    }
    Ok(())
}

/// Puts the mounts of container `id` into its OCI spec: they replace default mounts at the same
/// destination (a mount on `/dev` replaces everything below it), parents before children, and a
/// shared or slave bind makes the root's propagation match.
pub fn apply(spec: &mut Value, id: &str, points: &[MountPoint]) {
    if points.is_empty() {
        return;
    }
    let mut ordered: Vec<(u32, &MountPoint)> = (0..).zip(points).collect();
    ordered.sort_by_key(|(_, point)| point.destination.split('/').count());
    let destinations: BTreeSet<&str> = ordered
        .iter()
        .map(|(_, p)| p.destination.as_str())
        .collect();
    let over_dev = destinations.contains("/dev");
    if let Some(mounts) = spec["mounts"].as_array_mut() {
        mounts.retain(|mount| {
            let destination = mount["destination"].as_str().unwrap_or_default();
            !(destinations.contains(destination) || over_dev && destination.starts_with("/dev/"))
        });
        mounts.extend(ordered.iter().map(|(index, point)| point.oci(id, *index)));
    }
    let binds = || {
        ordered
            .iter()
            .map(|(_, point)| point)
            .filter(|p| p.kind == MountType::Bind)
    };
    let root = if binds().any(|p| p.propagation.ends_with("shared")) {
        Some("rshared")
    } else if binds().any(|p| p.propagation.ends_with("slave")) {
        Some("rslave")
    } else {
        None
    };
    if let Some(root) = root {
        spec["linux"]["rootfsPropagation"] = json!(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::config::HostConfig;

    fn host(json: Value) -> HostConfig {
        serde_json::from_value(json).expect("host config")
    }

    #[test]
    fn cleans_paths_like_go() {
        assert_eq!(clean("/data/"), "/data");
        assert_eq!(clean("/a/./b/../c"), "/a/c");
        assert_eq!(clean("//"), "/");
        assert_eq!(clean("/.."), "/");
        assert_eq!(clean("sub/../.."), "..");
    }

    #[test]
    fn binds_become_binds_or_volumes() {
        let bind = parse_bind("/Users/me/src:/src:ro", "").expect("bind");
        assert_eq!(bind.kind, MountType::Bind);
        assert_eq!(bind.source, "/Users/me/src");
        assert_eq!(bind.destination, "/src");
        assert_eq!(bind.mode, "ro");
        assert!(!bind.rw);
        assert_eq!(bind.propagation, "rprivate");
        assert!(bind.create_source);
        assert_eq!(
            bind.api(),
            json!({"Type": "bind", "Source": "/Users/me/src", "Destination": "/src",
                   "Mode": "ro", "RW": false, "Propagation": "rprivate"})
        );

        let volume = parse_bind("data:/var/lib/data:nocopy", "").expect("volume");
        assert_eq!(volume.kind, MountType::Volume);
        assert_eq!(volume.name, "data");
        assert!(volume.named && !volume.copy_data && volume.rw);

        let anonymous = parse_bind("/scratch", "").expect("anonymous");
        assert_eq!(anonymous.kind, MountType::Volume);
        assert!(!anonymous.named && anonymous.name.is_empty());

        let shared = parse_bind("/a:/b:rshared,z", "").expect("shared");
        assert_eq!(shared.propagation, "rshared");
        assert_eq!(shared.mode, "rshared,z");
    }

    #[test]
    fn bind_errors_match_moby() {
        for (raw, expected) in [
            ("", "invalid volume specification: ''"),
            ("/a::/b", "invalid volume specification: '/a::/b'"),
            ("/a:/b:/c:/d", "invalid volume specification: '/a:/b:/c:/d'"),
            ("/foo:rw", "invalid volume specification: '/foo:rw'"),
            ("/a:/b:rw,ro", "invalid mode: rw,ro"),
            ("/a:/b:fast", "invalid mode: fast"),
            (
                "/a:b",
                "invalid volume specification: '/a:b': invalid mount config for type \"bind\": \
                 invalid mount path: 'b' mount path must be absolute",
            ),
            (
                "/a:/",
                "invalid volume specification: '/a:/': invalid mount config for type \"bind\": \
                 invalid specification: destination can't be '/'",
            ),
            (
                "/a:/b:nocopy",
                "invalid volume specification: '/a:/b:nocopy': invalid mount config for type \
                 \"bind\": field VolumeOptions must not be specified",
            ),
            (
                "vol:/b:rshared",
                "invalid volume specification: 'vol:/b:rshared': invalid mount config for type \
                 \"volume\": field BindOptions must not be specified",
            ),
        ] {
            assert_eq!(parse_bind(raw, "").expect_err(raw), expected, "{raw}");
        }
    }

    #[test]
    fn mounts_are_validated_like_moby() {
        let check = |mount: Value| parse(&host(json!({"Mounts": [mount]}))).expect_err("invalid");
        assert_eq!(
            check(json!({"Type": "bind", "Source": "/a"})),
            "invalid mount config for type \"bind\": field Target must not be empty"
        );
        assert_eq!(
            check(json!({"Type": "bind", "Target": "/a"})),
            "invalid mount config for type \"bind\": field Source must not be empty"
        );
        assert_eq!(
            check(json!({"Type": "bind", "Source": "rel", "Target": "/a"})),
            "invalid mount config for type \"bind\": invalid mount path: 'rel' mount path must \
             be absolute"
        );
        assert_eq!(
            check(json!({"Type": "bind", "Source": "/a", "Target": "/b",
                         "BindOptions": {"Propagation": "sideways"}})),
            "invalid mount config for type \"bind\": invalid propagation mode: sideways"
        );
        assert_eq!(
            check(json!({"Type": "volume", "Target": "/a", "ReadOnly": true})),
            "invalid mount config for type \"volume\": must not set ReadOnly mode when using \
             anonymous volumes"
        );
        assert_eq!(
            check(json!({"Type": "volume", "Source": "v", "Target": "/a",
                         "VolumeOptions": {"Subpath": "../x"}})),
            "invalid mount config for type \"volume\": subpath must be a relative path within \
             the volume"
        );
        assert_eq!(
            check(json!({"Type": "tmpfs", "Source": "x", "Target": "/a"})),
            "invalid mount config for type \"tmpfs\": field Source must not be specified"
        );
        assert_eq!(
            check(json!({"Type": "floppy", "Target": "/a"})),
            "invalid mount config for type \"floppy\": mount type unknown"
        );
        assert_eq!(
            parse(&host(json!({
                "Binds": ["/a:/data"],
                "Mounts": [{"Type": "volume", "Source": "v", "Target": "/data/"}],
            })))
            .expect_err("duplicate"),
            "Duplicate mount point: /data/"
        );
        assert_eq!(
            parse(&host(json!({"Binds": ["/a:/data", "v:/data"]}))).expect_err("duplicate"),
            "Duplicate mount point: /data"
        );
    }

    #[test]
    fn mounts_parse_with_their_options() {
        let points = parse(&host(json!({
            "Mounts": [
                {"Type": "bind", "Source": "/Users/me", "Target": "/me", "ReadOnly": true,
                 "BindOptions": {"NonRecursive": true, "CreateMountpoint": true}},
                {"Type": "volume", "Source": "cache", "Target": "/cache",
                 "VolumeOptions": {"NoCopy": true, "Labels": {"a": "b"}, "Subpath": "x/y",
                                   "DriverConfig": {"Name": "", "Options": {"type": "tmpfs"}}}},
                {"Type": "tmpfs", "Target": "/scratch",
                 "TmpfsOptions": {"SizeBytes": 67_108_864, "Mode": 0o1770}},
            ],
            "Tmpfs": {"/run": "size=1m"},
            "VolumeDriver": "",
        })))
        .expect("valid");
        assert_eq!(points.len(), 4);
        let [bind, volume, tmpfs, run] = points.as_slice() else {
            panic!("four mounts");
        };
        assert!(!bind.rw && bind.non_recursive && bind.create_source && bind.mode.is_empty());
        assert_eq!(volume.driver, "local");
        assert_eq!(volume.mode, "z");
        assert_eq!(volume.subpath, "x/y");
        assert_eq!(volume.labels["a"], "b");
        assert_eq!(volume.driver_options["type"], "tmpfs");
        assert!(!volume.copy_data);
        assert_eq!(tmpfs.tmpfs_options, "size=64m,mode=1770");
        assert!(tmpfs.shown);
        assert_eq!(
            tmpfs.api(),
            json!({"Type": "tmpfs", "Source": "", "Destination": "/scratch", "Mode": "",
                   "RW": true, "Propagation": ""})
        );
        assert!(!run.shown);
        assert_eq!(run.tmpfs_options, "size=1m");
    }

    #[test]
    fn tmpfs_sizes_use_the_largest_exact_unit() {
        let size = |bytes| {
            tmpfs_options(
                Some(&TmpfsOptions {
                    size_bytes: bytes,
                    ..TmpfsOptions::default()
                }),
                false,
            )
            .expect("valid")
        };
        assert_eq!(size(1 << 30), "size=1g");
        assert_eq!(size(3 << 20), "size=3m");
        assert_eq!(size(1536), "size=1536");
        assert_eq!(size(4096), "size=4k");
        assert_eq!(size(1000), "size=1000");
        assert!(
            parse(&host(json!({"Tmpfs": {"/x": "speed=fast"}})))
                .expect_err("invalid")
                .contains("invalid tmpfs option")
        );
        assert_eq!(
            parse(&host(json!({"Tmpfs": {"x": ""}}))).expect_err("relative"),
            "invalid mount path: 'x' mount path must be absolute"
        );
    }

    #[test]
    fn volumes_from_modes() {
        assert_eq!(parse_volumes_from("data"), Ok(("data", true)));
        assert_eq!(parse_volumes_from("data:ro"), Ok(("data", false)));
        assert_eq!(parse_volumes_from("data:rw,z"), Ok(("data", true)));
        assert_eq!(
            parse_volumes_from("data:rshared"),
            Err("invalid mode: rshared".to_owned())
        );
        assert_eq!(
            parse_volumes_from("data:nocopy"),
            Err("invalid mode: nocopy".to_owned())
        );
        assert!(parse_volumes_from("").is_err());
    }

    #[test]
    fn oci_mounts_replace_defaults_and_mount_parents_first() {
        let mut spec = json!({
            "mounts": [
                {"destination": "/proc", "type": "proc", "source": "proc"},
                {"destination": "/dev/shm", "type": "tmpfs", "source": "shm"},
            ],
            "linux": {},
        });
        let mut bind = parse_bind("/Users/me/src:/app/src:ro", "").expect("bind");
        bind.backing = Backing::Path("/Users/me/src".to_owned());
        let mut volume = parse_bind("data:/app", "").expect("volume");
        volume.backing = Backing::Path("/var/lib/v/1/fs".to_owned());
        let mut shm = MountPoint::new(MountType::Tmpfs, "/dev/shm");
        shm.tmpfs_options = "size=1g,exec".to_owned();
        apply(&mut spec, "c1", &[bind, volume, shm]);
        assert_eq!(
            spec["mounts"],
            json!([
                {"destination": "/proc", "type": "proc", "source": "proc"},
                {"destination": "/app", "type": "bind", "source": "/var/lib/v/1/fs",
                 "options": ["rbind"]},
                {"destination": "/app/src", "type": "bind", "source": "/Users/me/src",
                 "options": ["rbind", "ro", "rprivate"]},
                {"destination": "/dev/shm", "type": "tmpfs", "source": "tmpfs",
                 "options": ["nosuid", "nodev", "rprivate", "size=1g", "exec"]},
            ])
        );
        assert!(spec["linux"].get("rootfsPropagation").is_none());
    }

    #[test]
    fn shared_binds_share_the_root() {
        let mut spec = json!({"mounts": [], "linux": {}});
        let bind = parse_bind("/a:/b:rshared", "").expect("bind");
        apply(&mut spec, "c1", &[bind]);
        assert_eq!(spec["linux"]["rootfsPropagation"], "rshared");
    }

    #[test]
    fn local_volumes_with_options_mount_their_file_system() {
        let mut volume = parse_bind("v:/v:ro", "").expect("volume");
        volume.backing = Backing::Mount {
            kind: "tmpfs".to_owned(),
            device: "tmpfs".to_owned(),
            options: vec!["size=1m".to_owned()],
        };
        assert_eq!(
            volume.oci("c1", 0),
            json!({"destination": "/v", "type": "tmpfs", "source": "tmpfs",
                   "options": ["size=1m", "ro"]})
        );
    }

    fn subpath_volume(subpath: &str, destination: &str) -> MountPoint {
        let host = host(json!({"Mounts": [{"Type": "volume", "Source": "data",
            "Target": destination, "VolumeOptions": {"Subpath": subpath}}]}));
        let mut point = parse(&host).expect("mounts").remove(0);
        point.source = "/var/lib/v/1/fs".to_owned();
        point.backing = Backing::Path("/var/lib/v/1/fs".to_owned());
        point
    }

    /// The runtime never sees the joined path (`<volume>/hack/root` could be a link to `/`), only
    /// the guest's mount of the subpath it resolved inside the volume.
    #[test]
    fn subpaths_mount_from_the_guest_resolved_mount_point() {
        let id = "ab".repeat(32);
        let plain = parse_bind("other:/plain", "").expect("volume");
        let mut plain = plain;
        plain.source = "/var/lib/v/2/fs".to_owned();
        plain.backing = Backing::Path("/var/lib/v/2/fs".to_owned());
        let points = [
            plain,
            subpath_volume("hack/root", "/volume"),
            subpath_volume("bar.txt", "/volume/file"),
        ];
        let mut spec = json!({"mounts": [], "linux": {}});
        apply(&mut spec, &id, &points);
        let sources: Vec<&str> = spec["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .map(|mount| mount["source"].as_str().expect("source"))
            .collect();
        assert_eq!(
            sources,
            [
                "/var/lib/v/2/fs".to_owned(),
                format!("/run/hafen-subpaths/{id}/1"),
                format!("/run/hafen-subpaths/{id}/2"),
            ]
        );
        assert!(sources.iter().all(|source| !source.contains("hack")));
        assert_eq!(
            subpaths(&points).expect("subpaths"),
            [
                SubpathMount {
                    index: 1,
                    base: "/var/lib/v/1/fs".to_owned(),
                    subpath: "hack/root".to_owned(),
                },
                SubpathMount {
                    index: 2,
                    base: "/var/lib/v/1/fs".to_owned(),
                    subpath: "bar.txt".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn subpaths_joined_by_an_older_hafen_are_refused() {
        let mut legacy = subpath_volume("hack/root", "/volume");
        legacy.backing = Backing::Path("/var/lib/v/1/fs/hack/root".to_owned());
        let error = subpaths(&[legacy]).expect_err("legacy");
        assert!(error.contains("recreate the container"), "{error}");
    }

    /// Moby's `TestMountIntoProc` (`-v /proc//sys`) fails, `TestMountIntoSys` and the entries
    /// lxcfs emulates do not (runc's `checkProcMount`).
    #[test]
    fn mounts_inside_proc_are_refused_as_runc_does() {
        let anonymous = |destination: &str| vec![MountPoint::anonymous(destination, LOCAL_DRIVER)];
        // `MountPoint::new` cleans the destination as Moby does.
        assert_eq!(
            check_proc(&anonymous("/proc//sys")),
            Err("\"/proc/sys\" cannot be mounted because it is inside /proc".to_owned())
        );
        let bind = parse_bind("/Users/me/fake:/proc/self/status", "").expect("bind");
        assert!(check_proc(&[bind]).is_err());
        let tmpfs = MountPoint::new(MountType::Tmpfs, "/proc");
        assert_eq!(
            check_proc(&[tmpfs]),
            Err("\"/proc\" cannot be mounted because it is not of type proc".to_owned())
        );
        for allowed in [
            "/sys/fs/cgroup",
            "/proc/cpuinfo",
            "/proc/sys/kernel/ns_last_pid",
            "/proc/sys/crypto/fips_enabled",
            "/procfs",
        ] {
            assert_eq!(check_proc(&anonymous(allowed)), Ok(()), "{allowed}");
        }
        // Not in youki's list, which the guest applies as well.
        for refused in ["/proc/pressure/cpu", "/proc/net/dev", "/proc/cpuinfo/x"] {
            assert!(check_proc(&anonymous(refused)).is_err(), "{refused}");
        }
    }
}
