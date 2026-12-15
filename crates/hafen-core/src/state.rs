//! The daemon's state on the host: one SQLite database in WAL mode (`~/.hafen/state/hafen.db`).
//!
//! The guest runs the containers and keeps the images (containerd), but what Docker knows about
//! a container beyond that (its name, its configuration as the client sent it, its state and
//! exit, its networks) and the networks themselves live here, so `docker ps -a` answers from the host even while the VM sleeps and the
//! containers outlive a restart of `hafend`.
//!
//! The schema is versioned with SQLite's `user_version` and changed only by appending to
//! [`MIGRATIONS`]; each migration runs in its own transaction. Tables keep the identifying
//! columns typed and the Docker objects as JSON documents, which their owners (e.g.
//! `hafen-api-docker`) serialize; new kinds of objects add their own table with a migration and
//! their own methods here, as networks did.
//!
//! Writes are small and rare (one per lifecycle change) and go straight to the database: WAL with
//! `synchronous = NORMAL` commits without waiting for the disk, and is durable across a crash of
//! `hafend` (only a power loss may lose the last commits). SQLite runs no thread of its own, so
//! an idle daemon does no work here.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, OptionalExtension as _, params};

/// The schema, one migration per version: `MIGRATIONS[n]` takes the database from version `n`
/// to `n + 1`. Never edit a released migration; append a new one.
pub const MIGRATIONS: &[&str] = &[
    // 1: containers.
    "CREATE TABLE containers (
        id TEXT PRIMARY KEY NOT NULL,
        name TEXT NOT NULL UNIQUE,
        created_nanos INTEGER NOT NULL,
        config TEXT NOT NULL,
        state TEXT NOT NULL
    ) STRICT;",
    // 2: networks.
    "CREATE TABLE networks (
        id TEXT PRIMARY KEY NOT NULL,
        name TEXT NOT NULL UNIQUE,
        config TEXT NOT NULL
    ) STRICT;",
];

/// Page cache of the connection, in KiB (SQLite's default is 2 MiB). The database is small and
/// read at start; a small cache keeps the daemon's idle footprint down.
const CACHE_KIB: u32 = 256;

/// A failed state operation.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot create {path}: {source}")]
    CreateDir {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("state database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the state database cannot use WAL mode (journal mode stays {0})")]
    NoWal(String),
    #[error(
        "the state database has schema version {found}, but this hafend knows only up to \
         {known}; it was written by a newer Hafen"
    )]
    TooNew { found: u32, known: u32 },
}

/// One container as stored. `config` and `state` are JSON documents of the container's owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRow {
    /// Full ID (64 hex digits).
    pub id: String,
    /// Unique name, with the leading `/`.
    pub name: String,
    /// Creation time in nanoseconds since the Unix epoch.
    pub created_nanos: i64,
    /// What does not change with the lifecycle (configuration, image).
    pub config: String,
    /// What does (status, exit code, times).
    pub state: String,
}

/// One network as stored. `config` is a JSON document of the network's owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkRow {
    /// Full ID (64 hex digits).
    pub id: String,
    /// Unique name.
    pub name: String,
    pub config: String,
}

/// The state database.
#[derive(Debug)]
pub struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    /// Opens (or creates) the database at `path` and brings its schema up to date. The
    /// directory is created with mode `0700`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            create_private_dir(dir).map_err(|source| StoreError::CreateDir {
                path: dir.display().to_string(),
                source,
            })?;
        }
        let connection = Connection::open(path)?;
        // WAL: readers never block the writer, and a commit appends instead of rewriting.
        let mode: String =
            connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::NoWal(mode));
        }
        Self::setup(connection)
    }

    /// A database in memory, for tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::setup(Connection::open_in_memory()?)
    }

    fn setup(mut connection: Connection) -> Result<Self, StoreError> {
        connection.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -{CACHE_KIB};
             PRAGMA journal_size_limit = 1048576;"
        ))?;
        migrate(&mut connection, MIGRATIONS)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        // A panic inside a statement leaves SQLite consistent (it rolls back).
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The schema version of the database.
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        Ok(user_version(&self.connection())?)
    }

    /// Every container, oldest first.
    pub fn containers(&self) -> Result<Vec<ContainerRow>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, name, created_nanos, config, state FROM containers
             ORDER BY created_nanos, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(ContainerRow {
                id: row.get(0)?,
                name: row.get(1)?,
                created_nanos: row.get(2)?,
                config: row.get(3)?,
                state: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One container by its full ID.
    pub fn container(&self, id: &str) -> Result<Option<ContainerRow>, StoreError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT id, name, created_nanos, config, state FROM containers WHERE id = ?1",
                [id],
                |row| {
                    Ok(ContainerRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        created_nanos: row.get(2)?,
                        config: row.get(3)?,
                        state: row.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Inserts a container, or replaces the one with its ID.
    pub fn put_container(&self, row: &ContainerRow) -> Result<(), StoreError> {
        self.connection().execute(
            "INSERT INTO containers (id, name, created_nanos, config, state)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET
                name = excluded.name, created_nanos = excluded.created_nanos,
                config = excluded.config, state = excluded.state",
            params![row.id, row.name, row.created_nanos, row.config, row.state],
        )?;
        Ok(())
    }

    /// Replaces a container's state; returns whether it exists.
    pub fn set_container_state(&self, id: &str, state: &str) -> Result<bool, StoreError> {
        let changed = self.connection().execute(
            "UPDATE containers SET state = ?2 WHERE id = ?1",
            params![id, state],
        )?;
        Ok(changed > 0)
    }

    /// Renames a container (`docker rename`); returns whether it exists. Fails if another
    /// container has the name.
    pub fn set_container_name(&self, id: &str, name: &str) -> Result<bool, StoreError> {
        let changed = self.connection().execute(
            "UPDATE containers SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        Ok(changed > 0)
    }

    /// Deletes a container; returns whether it existed.
    pub fn delete_container(&self, id: &str) -> Result<bool, StoreError> {
        let changed = self
            .connection()
            .execute("DELETE FROM containers WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    /// Every stored network, ordered by ID.
    pub fn networks(&self) -> Result<Vec<NetworkRow>, StoreError> {
        let connection = self.connection();
        let mut statement =
            connection.prepare("SELECT id, name, config FROM networks ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok(NetworkRow {
                id: row.get(0)?,
                name: row.get(1)?,
                config: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Inserts a network or replaces the one with the same ID.
    pub fn put_network(&self, row: &NetworkRow) -> Result<(), StoreError> {
        self.connection().execute(
            "INSERT INTO networks (id, name, config) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, config = excluded.config",
            params![row.id, row.name, row.config],
        )?;
        Ok(())
    }

    /// Deletes a network; returns whether it was stored.
    pub fn delete_network(&self, id: &str) -> Result<bool, StoreError> {
        let changed = self
            .connection()
            .execute("DELETE FROM networks WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn user_version(connection: &Connection) -> rusqlite::Result<u32> {
    connection.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Applies the `migrations` the database does not have yet, each in its own transaction
/// together with the new `user_version`.
fn migrate(connection: &mut Connection, migrations: &[&str]) -> Result<(), StoreError> {
    let known = u32::try_from(migrations.len()).unwrap_or(u32::MAX);
    let found = user_version(connection)?;
    if found > known {
        return Err(StoreError::TooNew { found, known });
    }
    for (version, migration) in (found..known).zip(&migrations[found as usize..]) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(migration)?;
        transaction.pragma_update(None, "user_version", version + 1)?;
        transaction.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, created_nanos: i64) -> ContainerRow {
        ContainerRow {
            id: id.to_owned(),
            name: name.to_owned(),
            created_nanos,
            config: r#"{"Image":"alpine"}"#.to_owned(),
            state: r#"{"Status":"created"}"#.to_owned(),
        }
    }

    /// A scratch directory, removed at the end.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hafen-state-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn containers_round_trip() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.containers().expect("list"), Vec::new());
        let a = row("a", "/first", 2);
        let b = row("b", "/second", 1);
        store.put_container(&a).expect("put a");
        store.put_container(&b).expect("put b");
        assert_eq!(store.containers().expect("list"), [b.clone(), a.clone()]);
        assert_eq!(store.container("a").expect("get"), Some(a.clone()));
        assert_eq!(store.container("c").expect("get"), None);

        assert!(
            store
                .set_container_state("a", r#"{"Status":"running"}"#)
                .expect("set")
        );
        assert!(!store.set_container_state("c", "{}").expect("set missing"));
        let updated = store.container("a").expect("get").expect("exists");
        assert_eq!(updated.state, r#"{"Status":"running"}"#);
        assert_eq!(updated.config, a.config);

        let mut replaced = a.clone();
        replaced.name = "/renamed".to_owned();
        store.put_container(&replaced).expect("replace");
        assert_eq!(store.container("a").expect("get"), Some(replaced));

        assert!(store.delete_container("a").expect("delete"));
        assert!(!store.delete_container("a").expect("delete again"));
        assert_eq!(store.containers().expect("list"), [b]);
    }

    #[test]
    fn networks_round_trip() {
        let store = Store::open_in_memory().expect("open");
        let network = |id: &str, name: &str| NetworkRow {
            id: id.to_owned(),
            name: name.to_owned(),
            config: format!(r#"{{"Name":"{name}"}}"#),
        };
        store.put_network(&network("b", "app")).expect("put");
        store.put_network(&network("a", "bridge")).expect("put");
        assert!(store.put_network(&network("c", "app")).is_err());
        let renamed = network("b", "web");
        store.put_network(&renamed).expect("replace");
        assert_eq!(
            store.networks().expect("list"),
            [network("a", "bridge"), renamed]
        );
        assert!(store.delete_network("b").expect("delete"));
        assert!(!store.delete_network("b").expect("delete again"));
        assert_eq!(store.networks().expect("list").len(), 1);
    }

    #[test]
    fn names_are_unique() {
        let store = Store::open_in_memory().expect("open");
        store.put_container(&row("a", "/web", 1)).expect("put");
        let error = store
            .put_container(&row("b", "/web", 2))
            .expect_err("duplicate name");
        assert!(error.to_string().contains("UNIQUE"), "{error}");
        store
            .put_container(&row("b", "/db", 2))
            .expect("put another");
        let error = store
            .set_container_name("b", "/web")
            .expect_err("rename to a taken name");
        assert!(error.to_string().contains("UNIQUE"), "{error}");
        assert!(store.set_container_name("b", "/api").expect("rename"));
        assert!(!store.set_container_name("c", "/x").expect("rename missing"));
        assert_eq!(
            store.containers().expect("list"),
            [row("a", "/web", 1), row("b", "/api", 2)]
        );
    }

    #[test]
    fn a_file_database_is_in_wal_mode_and_survives_reopening() {
        let scratch = Scratch::new("reopen");
        let path = scratch.0.join("nested").join("hafen.db");
        {
            let store = Store::open(&path).expect("create");
            store.put_container(&row("a", "/web", 1)).expect("put");
            let mode: String = store
                .connection()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("mode");
            assert_eq!(mode, "wal");
        }
        let mode = std::fs::metadata(path.parent().expect("dir"))
            .expect("dir exists")
            .permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
        let store = Store::open(&path).expect("reopen");
        assert_eq!(store.containers().expect("list"), [row("a", "/web", 1)]);
        assert_eq!(
            store.schema_version().expect("version") as usize,
            MIGRATIONS.len()
        );
    }

    #[test]
    fn migrations_run_once_and_in_order() {
        let mut connection = Connection::open_in_memory().expect("open");
        let first = ["CREATE TABLE a (x INTEGER);"];
        migrate(&mut connection, &first).expect("v1");
        assert_eq!(user_version(&connection).expect("version"), 1);
        // Running the same list again changes nothing (it would fail on the existing table).
        migrate(&mut connection, &first).expect("v1 again");
        connection
            .execute("INSERT INTO a (x) VALUES (1)", [])
            .expect("insert");

        let second = [
            first[0],
            "ALTER TABLE a ADD COLUMN y TEXT NOT NULL DEFAULT 'kept';",
        ];
        migrate(&mut connection, &second).expect("v2");
        assert_eq!(user_version(&connection).expect("version"), 2);
        let y: String = connection
            .query_row("SELECT y FROM a WHERE x = 1", [], |r| r.get(0))
            .expect("row kept");
        assert_eq!(y, "kept");
    }

    #[test]
    fn a_failed_migration_leaves_the_previous_version() {
        let mut connection = Connection::open_in_memory().expect("open");
        let broken = ["CREATE TABLE a (x INTEGER);", "CREATE TABLE b (; nonsense"];
        assert!(migrate(&mut connection, &broken).is_err());
        assert_eq!(user_version(&connection).expect("version"), 1);
    }

    #[test]
    fn refuses_a_database_from_a_newer_hafen() {
        let scratch = Scratch::new("newer");
        let path = scratch.0.join("hafen.db");
        drop(Store::open(&path).expect("create"));
        {
            let connection = Connection::open(&path).expect("open raw");
            connection
                .pragma_update(None, "user_version", 99)
                .expect("set version");
        }
        let error = Store::open(&path).expect_err("too new");
        assert!(
            matches!(error, StoreError::TooNew { found: 99, .. }),
            "{error}"
        );
    }
}
