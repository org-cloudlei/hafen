//! Where containers are kept across restarts of the daemon: behind [`ContainerStore`], in
//! `hafend` the SQLite database of [`hafen_core::state::Store`].
//!
//! A container is one row: the part that does not change with its lifecycle (`config`: command,
//! configuration, host configuration, image, log configuration and resolved mounts, as JSON) and
//! the part that does (`state`, with the current restart policy and count). Every
//! lifecycle change writes the state; nothing is read back while the daemon runs, the
//! in-memory index of [`Containers`](super::Containers) stays the source of truth until the next
//! start.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use hafen_core::state::ContainerRow;
use hafen_core::state::Store;
use serde::{Deserialize, Serialize};

use super::config::{Command, Config, HostConfig, RestartPolicy};
use super::health::StoredHealth;
use super::logs::LogConfig;
use super::network::{Attachment, Mode, NetState};
use super::restart::RestartManager;
use super::{Name, Record, State, Status};
use crate::networks::NetworkStore;
use crate::volumes::mounts::MountPoint;

/// Where the daemon keeps its objects across restarts.
#[derive(Clone)]
pub struct Stores {
    pub containers: Arc<dyn ContainerStore>,
    pub networks: Arc<dyn NetworkStore>,
}

impl Stores {
    /// Everything in the state database `store`.
    #[must_use]
    pub fn database(store: Arc<Store>) -> Self {
        Self {
            containers: Arc::clone(&store) as Arc<dyn ContainerStore>,
            networks: store,
        }
    }
}

impl std::fmt::Debug for Stores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stores").finish_non_exhaustive()
    }
}

/// Persistent storage of containers. The methods block briefly (a local SQLite write).
pub trait ContainerStore: Send + Sync + 'static {
    /// Every stored container.
    fn load(&self) -> Result<Vec<ContainerRow>, String>;

    /// Stores a new container (or replaces it).
    fn put(&self, row: &ContainerRow) -> Result<(), String>;

    /// Replaces the state of a stored container.
    fn put_state(&self, id: &str, state: &str) -> Result<(), String>;

    /// Renames a stored container (`name` with the leading `/`).
    fn rename(&self, id: &str, name: &str) -> Result<(), String>;

    /// Forgets a container.
    fn remove(&self, id: &str) -> Result<(), String>;
}

impl ContainerStore for Store {
    fn load(&self) -> Result<Vec<ContainerRow>, String> {
        self.containers().map_err(|e| e.to_string())
    }

    fn put(&self, row: &ContainerRow) -> Result<(), String> {
        self.put_container(row).map_err(|e| e.to_string())
    }

    fn put_state(&self, id: &str, state: &str) -> Result<(), String> {
        match self.set_container_state(id, state) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("container {id} is not stored")),
            Err(error) => Err(error.to_string()),
        }
    }

    fn rename(&self, id: &str, name: &str) -> Result<(), String> {
        match self.set_container_name(id, name) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("container {id} is not stored")),
            Err(error) => Err(error.to_string()),
        }
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        self.delete_container(id)
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// A store that forgets everything with the process (tests, and daemons without a state
/// directory).
#[derive(Debug, Default)]
pub struct MemoryStore(Mutex<BTreeMap<String, ContainerRow>>);

impl MemoryStore {
    fn rows(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ContainerRow>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ContainerStore for MemoryStore {
    fn load(&self) -> Result<Vec<ContainerRow>, String> {
        Ok(self.rows().values().cloned().collect())
    }

    fn put(&self, row: &ContainerRow) -> Result<(), String> {
        self.rows().insert(row.id.clone(), row.clone());
        Ok(())
    }

    fn put_state(&self, id: &str, state: &str) -> Result<(), String> {
        match self.rows().get_mut(id) {
            Some(row) => {
                state.clone_into(&mut row.state);
                Ok(())
            }
            None => Err(format!("container {id} is not stored")),
        }
    }

    fn rename(&self, id: &str, name: &str) -> Result<(), String> {
        let mut rows = self.rows();
        if rows.values().any(|row| row.id != id && row.name == name) {
            return Err(format!("the name {name} is stored for another container"));
        }
        match rows.get_mut(id) {
            Some(row) => {
                name.clone_into(&mut row.name);
                Ok(())
            }
            None => Err(format!("container {id} is not stored")),
        }
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        self.rows().remove(id);
        Ok(())
    }
}

/// The `config` document of a row.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredConfig {
    command: Command,
    config: Config,
    host_config: HostConfig,
    image_id: String,
    #[serde(default)]
    log_config: LogConfig,
    /// The `json-file` log; `None` with the `none` driver.
    #[serde(default)]
    log_path: Option<std::path::PathBuf>,
    #[serde(default)]
    mounts: Vec<MountPoint>,
}

/// The `state` document of a row. Times in nanoseconds since the Unix epoch.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredState {
    status: String,
    pid: u32,
    exit_code: i64,
    #[serde(default)]
    error: String,
    #[serde(default)]
    oom_killed: bool,
    #[serde(default)]
    started_at: Option<i64>,
    #[serde(default)]
    finished_at: Option<i64>,
    /// The current policy (`docker update --restart` changes it).
    #[serde(default)]
    restart_policy: RestartPolicy,
    #[serde(default)]
    restart_count: u64,
    /// Moby's `HasBeenManuallyStopped`: `unless-stopped` does not start it at boot.
    #[serde(default)]
    manually_stopped: bool,
    /// Network mode and networks (`docker network connect` changes them); `None`: no
    /// networking.
    #[serde(default)]
    networks: Option<StoredNetworks>,
    /// The health check's state (`State.Health`), if the container has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<StoredHealth>,
    /// Paused (`docker pause`); only written while true, so other rows keep their shape.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    paused: bool,
}

/// A container's networks: what it gets addresses on when it starts.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredNetworks {
    mode: Mode,
    attachments: Vec<Attachment>,
}

fn nanos(time: SystemTime) -> i64 {
    hafen_core::events::unix_nanos(time)
}

fn time(nanos: i64) -> SystemTime {
    let magnitude = Duration::from_nanos(nanos.unsigned_abs());
    if nanos >= 0 {
        UNIX_EPOCH + magnitude
    } else {
        UNIX_EPOCH - magnitude
    }
}

/// The `state` document of `state` and `net` (without what only a running container has).
pub(super) fn state_document(state: &State, net: &NetState) -> Result<String, String> {
    let stored = StoredState {
        status: state.status.as_str().to_owned(),
        pid: state.pid,
        exit_code: state.exit_code,
        error: state.error.clone(),
        oom_killed: state.oom_killed,
        started_at: state.started_at.map(nanos),
        finished_at: state.finished_at.map(nanos),
        restart_policy: state.restart_policy.clone(),
        restart_count: state.restart_count,
        manually_stopped: state.manually_stopped,
        networks: Some(StoredNetworks {
            mode: net.mode.clone(),
            attachments: net.attachments.clone(),
        }),
        health: state
            .health
            .as_ref()
            .map(|health| StoredHealth::of(health, nanos)),
        paused: state.paused,
    };
    serde_json::to_string(&stored).map_err(|e| format!("cannot encode the state: {e}"))
}

/// The row of a container.
pub(super) fn row(record: &Record, state: &State, net: &NetState) -> Result<ContainerRow, String> {
    let config = StoredConfig {
        command: record.command.clone(),
        config: record.config.clone(),
        host_config: record.host_config.clone(),
        image_id: record.image_id.clone(),
        log_config: record.log_config,
        log_path: record.log_path.clone(),
        mounts: record.mounts.clone(),
    };
    Ok(ContainerRow {
        id: record.id.clone(),
        name: record.name.get(),
        created_nanos: nanos(record.created),
        config: serde_json::to_string(&config)
            .map_err(|e| format!("cannot encode the configuration: {e}"))?,
        state: state_document(state, net)?,
    })
}

/// A container from its row, as it was last stored.
pub(super) fn from_row(row: &ContainerRow) -> Result<(Record, State, NetState), String> {
    let config: StoredConfig = serde_json::from_str(&row.config)
        .map_err(|e| format!("container {}: invalid configuration: {e}", row.id))?;
    let stored: StoredState = serde_json::from_str(&row.state)
        .map_err(|e| format!("container {}: invalid state: {e}", row.id))?;
    let status = Status::parse(&stored.status)
        .ok_or_else(|| format!("container {}: unknown status {:?}", row.id, stored.status))?;
    let record = Record {
        id: row.id.clone(),
        name: Name::new(row.name.clone()),
        created: time(row.created_nanos),
        command: config.command,
        config: config.config,
        host_config: config.host_config,
        image_id: config.image_id,
        log_config: config.log_config,
        log_path: config.log_path,
        mounts: config.mounts,
    };
    let net = stored
        .networks
        .map_or_else(NetState::isolated, |networks| NetState {
            mode: networks.mode,
            attachments: networks.attachments,
            active: None,
        });
    let state = State {
        status,
        pid: stored.pid,
        exit_code: stored.exit_code,
        error: stored.error,
        oom_killed: stored.oom_killed,
        started_at: stored.started_at.map(time),
        finished_at: stored.finished_at.map(time),
        live_since: None,
        exits: 0,
        removed: false,
        restart_policy: stored.restart_policy,
        restart_count: stored.restart_count,
        manually_stopped: stored.manually_stopped,
        restart: RestartManager::default(),
        health: stored.health.map(|health| health.health(time)),
        paused: stored.paused,
        pauses: 0,
    };
    Ok((record, state, net))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::containers::config::CreateBody;

    fn record() -> Record {
        let body: CreateBody = serde_json::from_value(json!({
            "Image": "alpine",
            "Cmd": ["sleep", "infinity"],
            "Env": ["A=1"],
            "Labels": {"com.example": "x"},
            "StopSignal": "SIGINT",
            "OnBuild": null,
            "Unknown": {"kept": true},
            "HostConfig": {"AutoRemove": true, "Memory": 1024, "GroupAdd": ["audio"]},
        }))
        .expect("valid body");
        Record {
            id: "a".repeat(64),
            name: Name::new("/web".to_owned()),
            created: UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
            command: Command {
                path: "sleep".to_owned(),
                args: vec!["infinity".to_owned()],
            },
            config: body.config,
            host_config: body.host_config,
            image_id: "sha256:0a1b".to_owned(),
            log_config: LogConfig::default(),
            log_path: Some("/tmp/containers/a/a-json.log".into()),
            mounts: vec![MountPoint::anonymous("/data", "local")],
        }
    }

    fn new_state() -> State {
        State::new(RestartPolicy::default())
    }

    fn isolated() -> NetState {
        NetState::isolated()
    }

    #[test]
    fn a_container_round_trips() {
        let record = record();
        let mut state = new_state();
        state.status = Status::Exited;
        state.exit_code = 137;
        state.error = "killed".to_owned();
        state.oom_killed = true;
        state.started_at = Some(UNIX_EPOCH + Duration::new(1_700_000_001, 5));
        state.finished_at = Some(UNIX_EPOCH + Duration::new(1_700_000_002, 0));
        state.exits = 3;
        state.restart_policy = RestartPolicy {
            name: "on-failure".to_owned(),
            maximum_retry_count: 5,
        };
        state.restart_count = 2;
        state.manually_stopped = true;
        state.live_since = Some(tokio::time::Instant::now());

        let net = NetState {
            mode: Mode::Bridge,
            attachments: vec![Attachment {
                network_id: "b".repeat(64),
                network_name: "app".to_owned(),
                aliases: vec!["db".to_owned()],
                ipv4: Some(std::net::Ipv4Addr::new(172, 18, 0, 5)),
                mac_address: None,
                ipam_config: json!({"IPv4Address": "172.18.0.5"}),
                driver_opts: serde_json::Value::Null,
            }],
            active: None,
        };
        let row = row(&record, &state, &net).expect("encode");
        assert_eq!(row.id, record.id);
        assert_eq!(row.name, "/web");
        assert_eq!(row.created_nanos, 1_700_000_000_123_456_789);
        let (loaded, loaded_state, loaded_net) = from_row(&row).expect("decode");
        assert_eq!(loaded_net, net);
        assert_eq!(loaded.id, record.id);
        assert_eq!(loaded.name.get(), record.name.get());
        assert_eq!(loaded.created, record.created);
        assert_eq!(loaded.command, record.command);
        assert_eq!(loaded.config, record.config);
        assert_eq!(loaded.host_config, record.host_config);
        assert_eq!(loaded.image_id, record.image_id);
        assert_eq!(loaded.log_config, record.log_config);
        assert_eq!(loaded.log_path, record.log_path);
        assert_eq!(loaded.mounts, record.mounts);
        // The exit counter, the monotonic start time and the back-off only matter to this
        // process.
        assert_eq!(
            loaded_state,
            State {
                exits: 0,
                live_since: None,
                ..state
            }
        );
        assert_eq!(loaded.config.extra["Unknown"], json!({"kept": true}));
    }

    #[test]
    fn rejects_broken_rows() {
        let good = row(&record(), &new_state(), &isolated()).expect("encode");
        let broken = ContainerRow {
            state: r#"{"Status":"sleeping","Pid":0,"ExitCode":0}"#.to_owned(),
            ..good.clone()
        };
        assert!(
            from_row(&broken)
                .expect_err("unknown status")
                .contains("sleeping")
        );
        let broken = ContainerRow {
            config: "{".to_owned(),
            ..good
        };
        assert!(
            from_row(&broken)
                .expect_err("bad JSON")
                .contains("configuration")
        );
    }

    #[test]
    fn the_sqlite_store_keeps_containers() {
        let store = Store::open_in_memory().expect("open");
        let row = row(&record(), &new_state(), &isolated()).expect("encode");
        ContainerStore::put(&store, &row).expect("put");
        let mut running = new_state();
        running.status = Status::Running;
        store
            .put_state(
                &row.id,
                &state_document(&running, &isolated()).expect("encode"),
            )
            .expect("put state");
        let loaded = ContainerStore::load(&store).expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            from_row(&loaded[0]).expect("decode").1.status,
            Status::Running
        );
        assert!(store.put_state("missing", "{}").is_err());
        ContainerStore::remove(&store, &row.id).expect("remove");
        assert_eq!(ContainerStore::load(&store).expect("load"), Vec::new());
    }

    /// Both stores rename a container in place and refuse a name another one has.
    #[test]
    fn stores_rename_containers() {
        let database: Arc<dyn ContainerStore> = Arc::new(Store::open_in_memory().expect("open"));
        let memory: Arc<dyn ContainerStore> = Arc::new(MemoryStore::default());
        for store in [database, memory] {
            let web = row(&record(), &new_state(), &isolated()).expect("encode");
            let db = ContainerRow {
                id: "d".repeat(64),
                name: "/db".to_owned(),
                ..web.clone()
            };
            store.put(&web).expect("put web");
            store.put(&db).expect("put db");
            assert!(store.rename(&web.id, "/db").is_err(), "taken name");
            store.rename(&web.id, "/api").expect("rename");
            assert!(store.rename("missing", "/x").is_err());
            let mut names: Vec<String> = store
                .load()
                .expect("load")
                .into_iter()
                .map(|row| row.name)
                .collect();
            names.sort();
            assert_eq!(names, ["/api", "/db"]);
            let loaded = store.load().expect("load");
            let api = loaded.iter().find(|r| r.id == web.id).expect("renamed row");
            assert_eq!(api.state, web.state, "the state is kept");
            assert_eq!(from_row(api).expect("decode").0.name.get(), "/api");
        }
    }
}
