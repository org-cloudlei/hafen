//! Volumes with Docker's semantics: the `local` driver's names and options, anonymous volumes,
//! references from containers (in use: `409`), the volume endpoints (`docker volume create`,
//! `ls`, `inspect`, `rm`, `prune`) and a container's mounts ([`mounts`]): binds of Mac paths
//! ([`host`]), volumes and tmpfs.
//!
//! The volumes themselves live in the guest ([`VolumeRuntime`]); which container uses which
//! volume is kept in memory and rebuilt from the stored containers' mounts at every start.
//!
//! Every change publishes Moby's volume event ([`events`]): `create` for a volume that did not
//! exist, `destroy` for each removed one, `mount`/`unmount` for each run of a container that
//! uses one, and `prune`.

pub mod api;
mod events;
pub mod host;
pub mod mounts;
pub mod runtime;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hafen_core::events::EventBus;
use serde::Deserialize;
use serde_json::{Value, json};

use self::host::{BindError, Shares};
use self::mounts::{Backing, LOCAL_DRIVER, MountPoint, MountType};
use self::runtime::{NewVolume, SubpathError, VolumeInfo, VolumeRuntime};
use crate::containers::runtime::RuntimeError;
use crate::query::{Filters, Query};
use crate::serde_util::null_default;

/// Label of anonymous volumes (Moby's `volume.AnonymousLabel`); `docker volume prune` removes
/// only these unless `all=true`.
pub const ANONYMOUS_LABEL: &str = "com.docker.volume.anonymous";

/// Characters of a `local` volume name, as Docker describes them.
const NAME_CHARS: &str = "[a-zA-Z0-9][a-zA-Z0-9_.-]";

/// A failed volume operation, with the HTTP status Moby answers it with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// `404`.
    #[error("{0}")]
    NotFound(String),
    /// `409`.
    #[error("{0}")]
    Conflict(String),
    /// `400`.
    #[error("{0}")]
    InvalidParameter(String),
    /// `500`.
    #[error("{0}")]
    Internal(String),
}

impl From<BindError> for Error {
    fn from(error: BindError) -> Self {
        match error {
            BindError::Missing(_) => {
                Self::InvalidParameter(mounts_error("bind", &error.to_string()))
            }
            BindError::NotShared { .. } => Self::InvalidParameter(error.to_string()),
            BindError::Create { .. } => Self::Internal(error.to_string()),
        }
    }
}

fn mounts_error(kind: &str, message: &str) -> String {
    format!("invalid mount config for type \"{kind}\": {message}")
}

fn failed(error: &RuntimeError) -> Error {
    Error::Internal(error.to_string())
}

/// The body of `POST /volumes/create`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateBody {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub driver: String,
    #[serde(default, deserialize_with = "null_default")]
    pub driver_opts: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub cluster_volume_spec: Option<Value>,
}

/// Whether `name` is a valid `local` volume name (`[a-zA-Z0-9][a-zA-Z0-9_.-]+`).
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() >= 2
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Checks the `local` driver's options (`validateOpts`): only `type`, `device` and `o`, and each
/// needs the others it goes with.
fn check_options(options: &BTreeMap<String, String>) -> Result<(), String> {
    for key in options.keys() {
        match key.as_str() {
            "type" | "device" | "o" => {}
            "size" => return Err("quota size requested but no quota support".to_owned()),
            other => return Err(format!("invalid option: \"{other}\"")),
        }
    }
    for (option, required) in [
        ("device", &["type"][..]),
        ("type", &["device"][..]),
        ("o", &["device", "type"][..]),
    ] {
        if options.contains_key(option)
            && let Some(missing) = required.iter().find(|r| !options.contains_key(**r))
        {
            return Err(format!("missing required option: \"{missing}\""));
        }
    }
    Ok(())
}

/// How a volume with driver options is mounted: a bind of a Mac path (`o=bind`), or its own
/// file system (`type=tmpfs`, `nfs`, …) mounted for each container.
fn backing(volume: &VolumeInfo, shares: &Shares) -> Result<Backing, Error> {
    let Some(kind) = volume.options.get("type") else {
        return Ok(Backing::Path(volume.mountpoint.clone()));
    };
    let device = volume.options.get("device").cloned().unwrap_or_default();
    let options: Vec<String> = volume.options.get("o").map_or_else(Vec::new, |o| {
        o.split(',')
            .filter(|o| !o.is_empty())
            .map(str::to_owned)
            .collect()
    });
    if options.iter().any(|o| o == "bind" || o == "rbind") {
        let guest = shares.resolve(&mounts::clean(&device), false)?;
        let recursive = options.iter().any(|o| o == "rbind");
        let mut options: Vec<String> = options
            .into_iter()
            .filter(|o| o != "bind" && o != "rbind")
            .collect();
        options.insert(0, if recursive { "rbind" } else { "bind" }.to_owned());
        return Ok(Backing::Mount {
            kind: "bind".to_owned(),
            device: guest,
            options,
        });
    }
    Ok(Backing::Mount {
        kind: kind.clone(),
        device,
        options,
    })
}

/// `CreatedAt`: RFC 3339 in seconds.
fn created_at(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    crate::time::rfc3339_nanos(UNIX_EPOCH + Duration::from_secs(secs))
}

/// A volume as `GET /volumes/{name}` returns it.
fn view(volume: &VolumeInfo) -> Value {
    let map_or_null = |map: &BTreeMap<String, String>| {
        if map.is_empty() {
            Value::Null
        } else {
            json!(map)
        }
    };
    json!({
        "CreatedAt": created_at(volume.created),
        "Driver": volume.driver,
        "Labels": map_or_null(&volume.labels),
        "Mountpoint": volume.mountpoint,
        "Name": volume.name,
        "Options": map_or_null(&volume.options),
        "Scope": "local",
    })
}

/// `key`, `key=value`, against labels.
fn label_matches(filter: &str, labels: &BTreeMap<String, String>) -> bool {
    match filter.split_once('=') {
        Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
        None => labels.contains_key(filter),
    }
}

fn check_filters(filters: &Filters, allowed: &[&str]) -> Result<(), Error> {
    match filters.unknown_key(allowed) {
        Some(key) => Err(Error::InvalidParameter(format!("invalid filter '{key}'"))),
        None => Ok(()),
    }
}

/// A boolean filter (`dangling`, `all`): `true`/`1` or `false`/`0`.
fn bool_filter(filters: &Filters, key: &str) -> Result<Option<bool>, Error> {
    let mut result = None;
    for value in filters.values(key) {
        let parsed = match value.as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            other => {
                return Err(Error::InvalidParameter(format!(
                    "invalid filter '{key}={other}'"
                )));
            }
        };
        result = Some(result.unwrap_or(false) || parsed);
    }
    Ok(result)
}

/// The daemon's volumes.
#[derive(Debug)]
pub struct Volumes<R> {
    runtime: std::sync::Arc<R>,
    /// Volume name → IDs of the containers that use it.
    refs: Mutex<HashMap<String, BTreeSet<String>>>,
    /// Serializes creating and removing volumes, so an unused volume cannot gain a user while
    /// it is removed and a volume's `create` event is published once.
    ops: tokio::sync::Mutex<()>,
    /// Held shared while volume subpaths are mounted in the guest ([`SubpathMounts`]) and
    /// exclusively while every leftover one is unmounted ([`Volumes::unmount_stale_subpaths`]),
    /// so that never unmounts what a create or start still uses.
    subpaths: std::sync::Arc<tokio::sync::RwLock<()>>,
    events: EventBus,
}

/// Volume subpaths of one container mounted in the guest ([`Volumes::mount_subpaths`]). They
/// are unmounted by [`Self::release`], or when this is dropped (a cancelled request), so no
/// mount outlives the operation that needed it.
#[must_use = "the subpaths stay mounted until released"]
pub(crate) struct SubpathMounts<R: VolumeRuntime> {
    runtime: std::sync::Arc<R>,
    /// The container whose mount points to unmount; `None` once done.
    id: Option<String>,
    lock: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl<R: VolumeRuntime> SubpathMounts<R> {
    /// Unmounts the subpaths. An error is logged: the mounts only stay in the guest, where the
    /// next start or restart of the daemon unmounts them.
    pub(crate) async fn release(mut self) {
        if let Some(id) = self.id.take() {
            unmount_logged(&*self.runtime, &id).await;
        }
        self.lock.take();
    }

    /// Nothing is mounted (the guest refused before mounting anything).
    fn disarm(mut self) {
        self.id.take();
    }
}

impl<R: VolumeRuntime> Drop for SubpathMounts<R> {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let runtime = std::sync::Arc::clone(&self.runtime);
        let lock = self.lock.take();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    unmount_logged(&*runtime, &id).await;
                    drop(lock);
                });
            }
            Err(_) => {
                tracing::warn!(container = %id, "volume subpaths left mounted; the next daemon start unmounts them");
            }
        }
    }
}

async fn unmount_logged<R: VolumeRuntime>(runtime: &R, id: &str) {
    if let Err(error) = runtime.unmount_subpaths(id).await {
        tracing::warn!(container = %id, %error, "cannot unmount volume subpaths");
    }
}

impl<R: VolumeRuntime> Volumes<R> {
    pub(crate) fn new(runtime: std::sync::Arc<R>, events: EventBus) -> Self {
        Self {
            runtime,
            refs: Mutex::new(HashMap::new()),
            ops: tokio::sync::Mutex::new(()),
            subpaths: std::sync::Arc::new(tokio::sync::RwLock::new(())),
            events,
        }
    }

    fn refs(&self) -> MutexGuard<'_, HashMap<String, BTreeSet<String>>> {
        // Single inserts and removes keep the map consistent after a panic.
        self.refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn users(&self, name: &str) -> Vec<String> {
        self.refs()
            .get(name)
            .map_or_else(Vec::new, |users| users.iter().cloned().collect())
    }

    /// Creates a volume (or returns the existing one), as `docker volume create` and
    /// `docker run -v name:/path` do; publishes `create` only for a new one, as Moby does. The
    /// caller holds `ops`.
    async fn ensure(
        &self,
        name: &str,
        driver: &str,
        options: BTreeMap<String, String>,
        labels: BTreeMap<String, String>,
    ) -> Result<VolumeInfo, Error> {
        let fail = |message: String| format!("create {name}: {message}");
        let driver = if driver.is_empty() {
            LOCAL_DRIVER
        } else {
            driver
        };
        if driver != LOCAL_DRIVER {
            return Err(Error::NotFound(fail(format!(
                "error looking up volume plugin {driver}: plugin \"{driver}\" not found"
            ))));
        }
        if !is_valid_name(name) {
            return Err(Error::InvalidParameter(fail(format!(
                "\"{name}\" includes invalid characters for a local volume name, only \
                 \"{NAME_CHARS}\" are allowed. If you intended to pass a host directory, use \
                 absolute path"
            ))));
        }
        check_options(&options).map_err(|message| Error::InvalidParameter(fail(message)))?;
        if let Some(existing) = self
            .runtime
            .volume(name)
            .await
            .map_err(|error| Error::Internal(fail(error.to_string())))?
        {
            return Ok(existing);
        }
        let volume = self
            .runtime
            .create_volume(NewVolume {
                name: name.to_owned(),
                driver: driver.to_owned(),
                options,
                labels,
            })
            .await
            .map_err(|error| Error::Internal(fail(error.to_string())))?;
        self.created(&volume);
        Ok(volume)
    }

    /// Removes volume `name` from the runtime and publishes `destroy`. The caller holds `ops`.
    async fn destroy(&self, name: &str) -> Result<(), RuntimeError> {
        self.runtime.remove_volume(name).await?;
        self.destroyed(name);
        Ok(())
    }

    /// `POST /volumes/create`.
    pub async fn create(&self, body: CreateBody) -> Result<Value, Error> {
        if body.cluster_volume_spec.is_some() {
            return Err(Error::InvalidParameter(
                "cluster volumes are not supported: this node is not a swarm manager".to_owned(),
            ));
        }
        let mut labels = body.labels;
        let name = if body.name.is_empty() {
            labels.insert(ANONYMOUS_LABEL.to_owned(), String::new());
            crate::containers::names::random_id().map_err(|e| Error::Internal(e.to_string()))?
        } else {
            body.name
        };
        let _ops = self.ops.lock().await;
        let volume = self
            .ensure(&name, &body.driver, body.driver_opts, labels)
            .await?;
        tracing::info!(volume = %volume.name, "volume created");
        Ok(view(&volume))
    }

    /// `GET /volumes/{name}`.
    pub async fn inspect(&self, name: &str) -> Result<Value, Error> {
        match self.runtime.volume(name).await.map_err(|e| failed(&e))? {
            Some(volume) => Ok(view(&volume)),
            None => Err(Error::NotFound(format!("get {name}: no such volume"))),
        }
    }

    /// `GET /volumes`.
    pub async fn list(&self, query: &Query) -> Result<Value, Error> {
        let filters = query.filters().map_err(Error::InvalidParameter)?;
        check_filters(&filters, &["dangling", "driver", "label", "name"])?;
        let dangling = bool_filter(&filters, "dangling")?;
        let mut volumes = self.runtime.volumes().await.map_err(|e| failed(&e))?;
        volumes.sort_by(|a, b| a.name.cmp(&b.name));
        let refs = self.refs().clone();
        let any = |key: &str, test: &dyn Fn(&str) -> bool| {
            let values = filters.values(key);
            values.is_empty() || values.iter().any(|v| test(v))
        };
        let listed: Vec<Value> = volumes
            .iter()
            .filter(|volume| {
                let used = refs
                    .get(&volume.name)
                    .is_some_and(|users| !users.is_empty());
                dangling.is_none_or(|dangling| dangling != used)
                    && any("name", &|v| volume.name.contains(v))
                    && any("driver", &|v| volume.driver == v)
                    && filters
                        .values("label")
                        .iter()
                        .all(|v| label_matches(v, &volume.labels))
            })
            .map(view)
            .collect();
        Ok(json!({"Volumes": listed, "Warnings": null}))
    }

    /// `DELETE /volumes/{name}`: `409` while a container uses it; `force` ignores a missing one.
    pub async fn remove(&self, name: &str, force: bool) -> Result<(), Error> {
        let _ops = self.ops.lock().await;
        let users = self.users(name);
        if !users.is_empty() {
            return Err(Error::Conflict(format!(
                "remove {name}: volume is in use - [{}]",
                users.join(", ")
            )));
        }
        match self.destroy(name).await {
            Ok(()) => {
                tracing::info!(volume = %name, "volume removed");
                Ok(())
            }
            Err(RuntimeError::NotFound(_)) if force => Ok(()),
            Err(RuntimeError::NotFound(_)) => {
                Err(Error::NotFound(format!("get {name}: no such volume")))
            }
            Err(error) => Err(Error::Internal(format!("remove {name}: {error}"))),
        }
    }

    /// `POST /volumes/prune`: unused anonymous volumes, or every unused one with `all=true`.
    pub async fn prune(&self, query: &Query) -> Result<Value, Error> {
        let filters = query.filters().map_err(Error::InvalidParameter)?;
        check_filters(&filters, &["all", "label", "label!"])?;
        let all = bool_filter(&filters, "all")?.unwrap_or(false);
        let _ops = self.ops.lock().await;
        let volumes = self.runtime.volumes().await.map_err(|e| failed(&e))?;
        let mut deleted = Vec::new();
        for volume in volumes {
            let wanted = (all || volume.labels.contains_key(ANONYMOUS_LABEL))
                && filters
                    .values("label")
                    .iter()
                    .all(|v| label_matches(v, &volume.labels))
                && !filters
                    .values("label!")
                    .iter()
                    .any(|v| label_matches(v, &volume.labels));
            if !wanted || !self.users(&volume.name).is_empty() {
                continue;
            }
            match self.destroy(&volume.name).await {
                Ok(()) | Err(RuntimeError::NotFound(_)) => deleted.push(volume.name),
                Err(error) => {
                    tracing::warn!(volume = %volume.name, %error, "cannot prune the volume");
                }
            }
        }
        deleted.sort();
        // The local driver reports no sizes, so nothing counts as reclaimed (as for Moby's
        // `SpaceReclaimed` here).
        self.pruned(0);
        let deleted = if deleted.is_empty() {
            Value::Null
        } else {
            json!(deleted)
        };
        Ok(json!({"VolumesDeleted": deleted, "SpaceReclaimed": 0}))
    }

    /// Resolves the mounts of new container `id`, in Moby's order: mounts of `--volumes-from`
    /// containers (`inherited`), overridden by its own binds, mounts and tmpfs mounts
    /// (`requested`), then an anonymous volume for each path of `Config.Volumes` that nothing
    /// is mounted on. Creates the volumes it names and marks them used by `id`; on an error
    /// nothing stays used or created (named volumes stay, as in Docker).
    pub(crate) async fn attach(
        &self,
        id: &str,
        inherited: Vec<MountPoint>,
        requested: Vec<MountPoint>,
        config_volumes: &[String],
        volume_driver: &str,
        shares: &Shares,
    ) -> Result<Vec<MountPoint>, Error> {
        let mut points: BTreeMap<String, MountPoint> = BTreeMap::new();
        for point in inherited.into_iter().chain(requested) {
            points.insert(point.destination.clone(), point);
        }
        for path in config_volumes {
            if !path.starts_with('/') {
                return Err(Error::InvalidParameter(format!(
                    "invalid mount path: '{path}' mount path must be absolute"
                )));
            }
            let destination = mounts::clean(path);
            if destination != "/" && !points.contains_key(&destination) {
                let driver = if volume_driver.is_empty() {
                    LOCAL_DRIVER
                } else {
                    volume_driver
                };
                points.insert(
                    destination.clone(),
                    MountPoint::anonymous(&destination, driver),
                );
            }
        }
        let mut points: Vec<MountPoint> = points.into_values().collect();

        let _ops = self.ops.lock().await;
        let mut used: Vec<String> = Vec::new();
        let mut created: Vec<String> = Vec::new();
        let result = self
            .resolve(&mut points, shares, &mut used, &mut created)
            .await;
        match result {
            Ok(()) => {
                let mut refs = self.refs();
                for name in used {
                    refs.entry(name).or_default().insert(id.to_owned());
                }
                Ok(points)
            }
            Err(error) => {
                for name in created {
                    if let Err(error) = self.destroy(&name).await {
                        tracing::warn!(volume = %name, %error, "cannot remove the volume");
                    }
                }
                Err(error)
            }
        }
    }

    async fn resolve(
        &self,
        points: &mut [MountPoint],
        shares: &Shares,
        used: &mut Vec<String>,
        created: &mut Vec<String>,
    ) -> Result<(), Error> {
        for point in points.iter_mut() {
            match point.kind {
                MountType::Tmpfs => {}
                MountType::Bind => {
                    let guest = shares.resolve_bind(&point.source, point.create_source)?;
                    point.backing = Backing::Path(guest);
                }
                MountType::Volume => {
                    let anonymous = point.name.is_empty();
                    let mut labels = std::mem::take(&mut point.labels);
                    if anonymous {
                        point.name = crate::containers::names::random_id()
                            .map_err(|e| Error::Internal(e.to_string()))?;
                        labels.insert(ANONYMOUS_LABEL.to_owned(), String::new());
                    }
                    let volume = self
                        .ensure(
                            &point.name,
                            &point.driver,
                            std::mem::take(&mut point.driver_options),
                            labels,
                        )
                        .await?;
                    if anonymous {
                        created.push(volume.name.clone());
                    }
                    used.push(volume.name.clone());
                    point.driver.clone_from(&volume.driver);
                    point.source.clone_from(&volume.mountpoint);
                    // A subpath stays apart from the volume's directory: the guest resolves it
                    // inside the volume when the container starts (`mount_subpaths`).
                    point.backing = backing(&volume, shares)?;
                    if !point.subpath.is_empty() && !matches!(point.backing, Backing::Path(_)) {
                        return Err(Error::InvalidParameter(format!(
                            "volume {}: Hafen supports Subpath only for volumes without \
                             driver options",
                            volume.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Copies the image's content into the new container's empty volumes (Docker's copy-up),
    /// for the volume mounts that want it.
    ///
    /// A subpath is copied into through the guest's mount of it, resolved inside the volume; a
    /// missing one or one leading out of the volume is skipped, the start reports it.
    pub(crate) async fn copy_up(&self, id: &str, points: &[MountPoint]) -> Result<(), Error> {
        for (position, point) in points.iter().enumerate() {
            let Backing::Path(target) = &point.backing else {
                continue;
            };
            if point.kind != MountType::Volume || !point.copy_data {
                continue;
            }
            let copied = if point.subpath_base().is_some() {
                let index = u32::try_from(position)
                    .map_err(|_| Error::Internal("too many mounts".to_owned()))?;
                let mounted = self
                    .mount_subpaths(id, std::slice::from_ref(point), index)
                    .await;
                let mounts = match mounted {
                    Ok(mounts) => mounts,
                    Err(SubpathError::NotAccessible(_) | SubpathError::EscapesBase(_)) => continue,
                    Err(SubpathError::Failed(message)) => {
                        return Err(Error::Internal(format!(
                            "cannot copy {} into volume {}: {message}",
                            point.destination, point.name
                        )));
                    }
                };
                let target = hafen_guest_api::subpath_mount_point(id, index);
                let copied = self.runtime.copy_up(id, &point.destination, &target).await;
                mounts.release().await;
                copied
            } else {
                self.runtime.copy_up(id, &point.destination, target).await
            };
            let copied = copied.map_err(|error| {
                Error::Internal(format!(
                    "cannot copy {} into volume {}: {error}",
                    point.destination, point.name
                ))
            })?;
            if copied {
                tracing::debug!(container = %id, volume = %point.name, "copied image content");
            }
        }
        Ok(())
    }

    /// Mounts the volume subpaths of container `id` among `points` in the guest, where its OCI
    /// spec mounts them from (Moby resolves them when the container starts). `first` is the index
    /// of `points[0]` among the container's mounts. They stay mounted until the returned
    /// [`SubpathMounts`] is released or dropped; nothing is mounted on an error.
    pub(crate) async fn mount_subpaths(
        &self,
        id: &str,
        points: &[MountPoint],
        first: u32,
    ) -> Result<SubpathMounts<R>, SubpathError> {
        let mut subpaths = mounts::subpaths(points).map_err(SubpathError::Failed)?;
        for subpath in &mut subpaths {
            subpath.index = subpath
                .index
                .checked_add(first)
                .ok_or_else(|| SubpathError::Failed("too many mounts".to_owned()))?;
        }
        let lock = std::sync::Arc::clone(&self.subpaths).read_owned().await;
        // Armed before the guest is asked: a cancelled request still unmounts what it may have
        // mounted.
        let mounts = SubpathMounts {
            runtime: std::sync::Arc::clone(&self.runtime),
            id: (!subpaths.is_empty()).then(|| id.to_owned()),
            lock: Some(lock),
        };
        if subpaths.is_empty() {
            return Ok(mounts);
        }
        match self.runtime.mount_subpaths(id, subpaths).await {
            Ok(()) => Ok(mounts),
            Err(error @ (SubpathError::NotAccessible(_) | SubpathError::EscapesBase(_))) => {
                // The guest checks every subpath before it mounts one.
                mounts.disarm();
                Err(error)
            }
            Err(error) => {
                // It may have failed half way; the guest also cleans up, this makes sure.
                mounts.release().await;
                Err(error)
            }
        }
    }

    /// Unmounts what [`mount_subpaths`](Self::mount_subpaths) mounted for container `id`, if
    /// anything (a daemon that stopped while mounting them). Called under the container's
    /// operation lock, when it is removed.
    pub(crate) async fn unmount_subpaths(&self, id: &str) {
        let _lock = self.subpaths.read().await;
        unmount_logged(&*self.runtime, id).await;
    }

    /// Unmounts the volume subpaths that are mounted in the guest although no create or start
    /// uses them: those a daemon left behind that stopped while the VM kept running. Waits for
    /// the creates and starts that use some.
    pub(crate) async fn unmount_stale_subpaths(&self) {
        let _lock = self.subpaths.write().await;
        if let Err(error) = self.runtime.unmount_all_subpaths().await {
            tracing::warn!(%error, "cannot unmount leftover volume subpaths");
        }
    }

    /// Container `id`, loaded from the state database, uses the volumes of its `points` again.
    pub(crate) fn adopt(&self, id: &str, points: &[MountPoint]) {
        let mut refs = self.refs();
        for point in points.iter().filter(|p| p.kind == MountType::Volume) {
            refs.entry(point.name.clone())
                .or_default()
                .insert(id.to_owned());
        }
    }

    /// Container `id` no longer uses its volumes (it was removed). With `remove_anonymous`
    /// (`docker rm -v`, `--rm`), its anonymous volumes that nothing else uses are removed.
    pub(crate) async fn detach(&self, id: &str, points: &[MountPoint], remove_anonymous: bool) {
        let mut unused = Vec::new();
        {
            let mut refs = self.refs();
            for point in points.iter().filter(|p| p.kind == MountType::Volume) {
                if let Some(users) = refs.get_mut(&point.name) {
                    users.remove(id);
                    if users.is_empty() {
                        refs.remove(&point.name);
                        if !point.named {
                            unused.push(point.name.clone());
                        }
                    }
                }
            }
        }
        if !remove_anonymous {
            return;
        }
        let _ops = self.ops.lock().await;
        for name in unused {
            if !self.users(&name).is_empty() {
                continue;
            }
            match self.destroy(&name).await {
                Ok(()) | Err(RuntimeError::NotFound(_)) => {
                    tracing::info!(volume = %name, container = %id, "anonymous volume removed");
                }
                Err(error) => tracing::warn!(volume = %name, %error, "cannot remove the volume"),
            }
        }
    }
}

#[cfg(test)]
mod tests;
