//! The volume endpoints and containers' mounts end to end through [`Api::handle`], on the
//! [`FakeRuntime`].

use std::path::PathBuf;

use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::ANONYMOUS_LABEL;
use super::host::SharedDir;
use crate::containers::fake::FakeRuntime;
use crate::{Api, ApiRequest, Engine, SystemState};

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

/// A directory shared with the "VM", removed on drop.
struct Shared(PathBuf);

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    api: Api<Running, FakeRuntime>,
    runtime: FakeRuntime,
    shared: Shared,
}

fn harness() -> Harness {
    let runtime = FakeRuntime::default();
    let shared = std::env::temp_dir().join(format!(
        "hafen-volumes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::fs::create_dir_all(&shared).expect("create the shared directory");
    let api = Api::new(hafen_core::host::Host::detect(), Running, runtime.clone()).with_shares([
        SharedDir {
            path: shared.clone(),
            read_only: false,
        },
    ]);
    Harness {
        api,
        runtime,
        shared: Shared(shared),
    }
}

impl Harness {
    async fn call(&self, request: ApiRequest) -> (StatusCode, Value) {
        let response = self.api.handle(request).await;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("infallible")
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON body")
        };
        (status, body)
    }

    async fn get(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::GET, target)).await
    }

    async fn post(&self, target: &str, body: &Value) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::POST, target).json(body))
            .await
    }

    async fn delete(&self, target: &str) -> (StatusCode, Value) {
        self.call(ApiRequest::new(Method::DELETE, target)).await
    }

    /// Creates a container with `host_config` and returns its ID, or the error.
    async fn try_create(&self, name: &str, body: Value) -> Result<String, (StatusCode, String)> {
        let (status, response) = self
            .post(&format!("/v1.47/containers/create?name={name}"), &body)
            .await;
        if status == StatusCode::CREATED {
            Ok(response["Id"].as_str().expect("Id").to_owned())
        } else {
            Err((status, message(&response).to_owned()))
        }
    }

    async fn create(&self, name: &str, host_config: Value) -> String {
        self.try_create(
            name,
            json!({"Image": "alpine", "Cmd": ["sleep", "60"], "HostConfig": host_config}),
        )
        .await
        .expect("created")
    }

    async fn mounts(&self, name: &str) -> Value {
        let (status, body) = self.get(&format!("/containers/{name}/json")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["Mounts"].clone()
    }

    /// The OCI mounts of container `id` beyond Docker's defaults.
    fn oci_mounts(&self, id: &str) -> Vec<Value> {
        let spec = self.runtime.created(id).expect("created").spec;
        spec["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .filter(|m| {
                const DEFAULTS: [&str; 6] = [
                    "/proc",
                    "/dev",
                    "/dev/pts",
                    "/sys",
                    "/sys/fs/cgroup",
                    "/dev/mqueue",
                ];
                let destination = m["destination"].as_str().expect("destination");
                let default_shm = destination == "/dev/shm" && m["source"] == "shm";
                !DEFAULTS.contains(&destination) && !default_shm
            })
            .cloned()
            .collect()
    }

    async fn volume_names(&self, query: &str) -> Vec<String> {
        let (status, body) = self.get(&format!("/volumes{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["Volumes"]
            .as_array()
            .expect("volumes")
            .iter()
            .map(|v| v["Name"].as_str().expect("name").to_owned())
            .collect()
    }
}

fn message(body: &Value) -> &str {
    body["message"].as_str().expect("error message")
}

#[tokio::test]
async fn volume_lifecycle() {
    let h = harness();
    let (status, volume) = h
        .post(
            "/v1.47/volumes/create",
            &json!({"Name": "data", "Driver": "local", "DriverOpts": {}, "Labels": {"app": "db"}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{volume}");
    assert_eq!(
        volume,
        json!({
            "CreatedAt": "2025-12-06T05:46:40Z",
            "Driver": "local",
            "Labels": {"app": "db"},
            "Mountpoint": "/volumes/data",
            "Name": "data",
            "Options": null,
            "Scope": "local",
        })
    );
    // Creating it again returns the same volume.
    let (status, again) = h.post("/volumes/create", &json!({"Name": "data"})).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(again, volume);
    assert_eq!(h.get("/volumes/data").await, (StatusCode::OK, volume));

    let (status, list) = h.get("/volumes").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["Warnings"], Value::Null);
    assert_eq!(h.volume_names("").await, ["data"]);

    assert_eq!(h.delete("/volumes/data").await.0, StatusCode::NO_CONTENT);
    let (status, body) = h.get("/volumes/data").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "get data: no such volume");
    let (status, body) = h.delete("/volumes/data").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(message(&body), "get data: no such volume");
    assert_eq!(
        h.delete("/volumes/data?force=1").await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn volume_create_errors_match_docker() {
    let h = harness();
    for (body, status, expected) in [
        (
            json!({"Name": "a/b"}),
            StatusCode::BAD_REQUEST,
            "create a/b: \"a/b\" includes invalid characters for a local volume name, only \
             \"[a-zA-Z0-9][a-zA-Z0-9_.-]\" are allowed. If you intended to pass a host \
             directory, use absolute path",
        ),
        (
            json!({"Name": "v", "DriverOpts": {"foo": "bar"}}),
            StatusCode::BAD_REQUEST,
            "create v: \"v\" includes invalid characters for a local volume name, only \
             \"[a-zA-Z0-9][a-zA-Z0-9_.-]\" are allowed. If you intended to pass a host \
             directory, use absolute path",
        ),
        (
            json!({"Name": "vol", "DriverOpts": {"foo": "bar"}}),
            StatusCode::BAD_REQUEST,
            "create vol: invalid option: \"foo\"",
        ),
        (
            json!({"Name": "vol", "DriverOpts": {"type": "tmpfs"}}),
            StatusCode::BAD_REQUEST,
            "create vol: missing required option: \"device\"",
        ),
        (
            json!({"Name": "vol", "DriverOpts": {"o": "size=1m", "device": "tmpfs"}}),
            StatusCode::BAD_REQUEST,
            "create vol: missing required option: \"type\"",
        ),
        (
            json!({"Name": "vol", "Driver": "nfs-plugin"}),
            StatusCode::NOT_FOUND,
            "create vol: error looking up volume plugin nfs-plugin: plugin \"nfs-plugin\" not \
             found",
        ),
    ] {
        let (got, response) = h.post("/volumes/create", &body).await;
        assert_eq!((got, message(&response)), (status, expected), "{body}");
    }
}

#[tokio::test]
async fn unnamed_volumes_are_anonymous() {
    let h = harness();
    let (status, volume) = h.post("/volumes/create", &json!({})).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(volume["Name"].as_str().expect("name").len(), 64);
    assert_eq!(volume["Labels"], json!({ANONYMOUS_LABEL: ""}));
}

#[tokio::test]
async fn named_volumes_are_created_on_use_and_conflict_while_used() {
    let h = harness();
    let id = h
        .create(
            "db",
            json!({"Binds": ["pgdata:/var/lib/postgresql/data", "cache:/cache:ro,nocopy"]}),
        )
        .await;
    assert!(h.runtime.has_volume("pgdata") && h.runtime.has_volume("cache"));
    assert_eq!(
        h.mounts("db").await,
        json!([
            {"Type": "volume", "Name": "cache", "Source": "/volumes/cache",
             "Destination": "/cache", "Driver": "local", "Mode": "ro,nocopy", "RW": false,
             "Propagation": ""},
            {"Type": "volume", "Name": "pgdata", "Source": "/volumes/pgdata",
             "Destination": "/var/lib/postgresql/data", "Driver": "local", "Mode": "z",
             "RW": true, "Propagation": ""},
        ])
    );
    assert_eq!(
        h.oci_mounts(&id),
        [
            json!({"destination": "/cache", "type": "bind", "source": "/volumes/cache",
                   "options": ["rbind", "ro"]}),
            json!({"destination": "/var/lib/postgresql/data", "type": "bind",
                   "source": "/volumes/pgdata", "options": ["rbind"]}),
        ]
    );

    let (status, body) = h.delete("/volumes/pgdata").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message(&body),
        format!("remove pgdata: volume is in use - [{id}]")
    );
    assert_eq!(
        h.volume_names("?filters={\"dangling\":[\"true\"]}").await,
        Vec::<String>::new()
    );
    assert_eq!(
        h.volume_names("?filters={\"dangling\":[\"false\"]}").await,
        ["cache", "pgdata"]
    );

    // `rm -v` keeps named volumes.
    assert_eq!(
        h.delete("/containers/db?v=1").await.0,
        StatusCode::NO_CONTENT
    );
    assert!(h.runtime.has_volume("pgdata"));
    assert_eq!(
        h.volume_names("?filters={\"dangling\":[\"1\"]}").await,
        ["cache", "pgdata"]
    );
    assert_eq!(h.delete("/volumes/pgdata").await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn anonymous_volumes_come_from_config_volumes_and_go_with_rm_v() {
    let h = harness();
    let id = h
        .try_create(
            "app",
            json!({"Image": "alpine", "Cmd": ["true"], "Volumes": {"/data": {}, "/cache/": {}},
                   "HostConfig": {"Binds": ["named:/cache"]}}),
        )
        .await
        .expect("created");
    let mounts = h.mounts("app").await;
    let anonymous = &mounts[1];
    assert_eq!(anonymous["Destination"], "/data");
    assert_eq!(anonymous["Mode"], "");
    assert_eq!(anonymous["RW"], true);
    let name = anonymous["Name"].as_str().expect("name").to_owned();
    assert_eq!(name.len(), 64);
    let (_, volume) = h.get(&format!("/volumes/{name}")).await;
    assert_eq!(volume["Labels"], json!({ANONYMOUS_LABEL: ""}));
    // `/cache` is the named volume of the bind, not another anonymous one.
    assert_eq!(mounts[0]["Name"], "named");
    assert_eq!(mounts.as_array().expect("mounts").len(), 2);

    assert_eq!(
        h.delete(&format!("/containers/{id}?v=true")).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(!h.runtime.has_volume(&name), "anonymous volume removed");
    assert!(h.runtime.has_volume("named"), "named volume kept");
}

#[tokio::test]
async fn rm_without_v_leaves_anonymous_volumes_for_prune() {
    let h = harness();
    let id = h
        .create(
            "app",
            json!({"Mounts": [{"Type": "volume", "Target": "/data"}]}),
        )
        .await;
    let name = h.mounts("app").await[0]["Name"]
        .as_str()
        .expect("name")
        .to_owned();
    h.post("/volumes/create", &json!({"Name": "keep"})).await;

    let (status, report) = h.post("/volumes/prune", &json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report, json!({"VolumesDeleted": null, "SpaceReclaimed": 0}));

    assert_eq!(
        h.delete(&format!("/containers/{id}")).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(h.runtime.has_volume(&name));
    let (_, report) = h.post("/volumes/prune", &json!({})).await;
    assert_eq!(report["VolumesDeleted"], json!([name]));
    assert!(h.runtime.has_volume("keep"), "named volumes need all=true");
    let (_, report) = h
        .post("/volumes/prune?filters={\"all\":[\"true\"]}", &json!({}))
        .await;
    assert_eq!(report["VolumesDeleted"], json!(["keep"]));
    let (status, body) = h
        .post(
            "/volumes/prune?filters={\"dangling\":[\"true\"]}",
            &json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message(&body), "invalid filter 'dangling'");
}

#[tokio::test]
async fn auto_remove_takes_anonymous_volumes_along() {
    let h = harness();
    let (status, body) = h
        .post(
            "/containers/create?name=once",
            &json!({"Image": "alpine", "Cmd": ["true"], "Volumes": {"/tmp/work": {}},
                    "HostConfig": {"AutoRemove": true}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let name = h.mounts("once").await[0]["Name"]
        .as_str()
        .expect("name")
        .to_owned();
    assert!(h.runtime.has_volume(&name));
    // As `docker run --rm` does: wait for the removal first, then start.
    let empty = json!({});
    let wait = h.post("/containers/once/wait?condition=removed", &empty);
    let start = h.post("/containers/once/start", &empty);
    let ((waited, _), (started, _)) = tokio::join!(wait, start);
    assert_eq!(started, StatusCode::NO_CONTENT);
    assert_eq!(waited, StatusCode::OK);
    // The removal finishes right after the waiters are told.
    for _ in 0..100 {
        if !h.runtime.has_volume(&name) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!h.runtime.has_volume(&name));
}

#[tokio::test]
async fn bind_mounts_of_shared_paths() {
    let h = harness();
    let shared = h.shared.0.clone();
    let source = shared.join("project").display().to_string();
    let canonical_shared = std::fs::canonicalize(&shared).expect("canonical");
    // `--mount` needs an existing source.
    std::fs::create_dir(&source).expect("mkdir");
    let id = h
        .create(
            "dev",
            json!({"Binds": [format!("{source}:/src")],
                   "Mounts": [{"Type": "bind", "Source": source, "Target": "/ro",
                               "ReadOnly": true, "BindOptions": {"Propagation": "rslave"}}]}),
        )
        .await;

    assert_eq!(
        h.mounts("dev").await,
        json!([
            {"Type": "bind", "Source": source, "Destination": "/ro", "Mode": "",
             "RW": false, "Propagation": "rslave"},
            {"Type": "bind", "Source": source, "Destination": "/src", "Mode": "",
             "RW": true, "Propagation": "rprivate"},
        ])
    );
    // The guest sees the share at the configured path, whatever the Mac resolves it to.
    let guest = shared.join("project").display().to_string();
    assert!(canonical_shared.exists());
    assert_eq!(
        h.oci_mounts(&id),
        [
            json!({"destination": "/ro", "type": "bind", "source": guest,
                   "options": ["rbind", "ro", "rslave"]}),
            json!({"destination": "/src", "type": "bind", "source": guest,
                   "options": ["rbind", "rprivate"]}),
        ]
    );
    let spec = h.runtime.created(&id).expect("created").spec;
    assert_eq!(spec["linux"]["rootfsPropagation"], "rslave");

    // `-v` creates a missing source directory.
    let new = shared.join("new/dir");
    h.create("new", json!({"Binds": [format!("{}:/new", new.display())]}))
        .await;
    assert!(new.is_dir());
}

#[tokio::test]
async fn bind_mount_errors() {
    let h = harness();
    let missing = h.shared.0.join("missing").display().to_string();
    let (status, error) = h
        .try_create(
            "ma",
            json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {
                "Mounts": [{"Type": "bind", "Source": missing, "Target": "/x"}]}}),
        )
        .await
        .expect_err("missing source");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error,
        format!(
            "invalid mount config for type \"bind\": bind source path does not exist: {missing}"
        )
    );

    let (status, error) = h
        .try_create(
            "mb",
            json!({"Image": "alpine", "Cmd": ["true"],
                   "HostConfig": {"Binds": ["/opt/hafen-not-shared:/x"]}}),
        )
        .await
        .expect_err("not shared");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        error.starts_with(
            "Mounts denied: the path /opt/hafen-not-shared is not shared from the host"
        ),
        "{error}"
    );
    assert!(!std::path::Path::new("/opt/hafen-not-shared").exists());

    let (status, error) = h
        .try_create(
            "mc",
            json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {"Binds": ["/a:/b:fast"]}}),
        )
        .await
        .expect_err("invalid mode");
    assert_eq!(
        (status, error.as_str()),
        (StatusCode::BAD_REQUEST, "invalid mode: fast")
    );

    // Nothing of the failed creates is left: names are free, no volumes.
    assert_eq!(h.volume_names("").await, Vec::<String>::new());
    h.create("ma", json!({})).await;
}

#[tokio::test]
async fn tmpfs_mounts() {
    let h = harness();
    let id = h
        .create(
            "tmp",
            json!({"Tmpfs": {"/run": "size=1m"},
                   "Mounts": [{"Type": "tmpfs", "Target": "/scratch",
                               "TmpfsOptions": {"SizeBytes": 67_108_864, "Mode": 0o700}}]}),
        )
        .await;
    // `--tmpfs` mounts are not mount points; `--mount type=tmpfs` ones are.
    assert_eq!(
        h.mounts("tmp").await,
        json!([{"Type": "tmpfs", "Source": "", "Destination": "/scratch", "Mode": "",
                "RW": true, "Propagation": ""}])
    );
    assert_eq!(
        h.oci_mounts(&id),
        [
            json!({"destination": "/run", "type": "tmpfs", "source": "tmpfs",
                   "options": ["noexec", "nosuid", "nodev", "rprivate", "size=1m"]}),
            json!({"destination": "/scratch", "type": "tmpfs", "source": "tmpfs",
                   "options": ["noexec", "nosuid", "nodev", "rprivate", "size=64m",
                               "mode=700"]}),
        ]
    );
}

#[tokio::test]
async fn volumes_from_copies_mounts_and_their_users() {
    let h = harness();
    let source = h
        .create(
            "data",
            json!({"Binds": ["shared:/shared"], "Tmpfs": {"/tmp": ""}}),
        )
        .await;
    let id = h.create("app", json!({"VolumesFrom": ["data:ro"]})).await;
    assert_eq!(
        h.mounts("app").await,
        json!([{"Type": "volume", "Name": "shared", "Source": "/volumes/shared",
                "Destination": "/shared", "Driver": "local", "Mode": "z", "RW": false,
                "Propagation": ""}])
    );
    assert_eq!(
        h.oci_mounts(&id),
        [
            json!({"destination": "/shared", "type": "bind", "source": "/volumes/shared",
                "options": ["rbind", "ro"]})
        ]
    );
    assert_eq!(
        h.delete(&format!("/containers/{source}")).await.0,
        StatusCode::NO_CONTENT
    );
    let (status, body) = h.delete("/volumes/shared").await;
    assert_eq!(status, StatusCode::CONFLICT, "still used by app: {body}");

    let (status, error) = h
        .try_create(
            "xx",
            json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {"VolumesFrom": ["nope"]}}),
        )
        .await
        .expect_err("no such container");
    // Moby reports a missing source as an invalid parameter, not as a missing container.
    assert_eq!(
        (status, error.as_str()),
        (StatusCode::BAD_REQUEST, "No such container: nope")
    );
    let (status, error) = h
        .try_create(
            "yy",
            json!({"Image": "alpine", "Cmd": ["true"], "HostConfig": {"VolumesFrom": ["nope:ro"]}}),
        )
        .await
        .expect_err("no such container");
    assert_eq!(
        (status, error.as_str()),
        (StatusCode::BAD_REQUEST, "No such container: nope")
    );
    let (status, _) = h.get("/containers/xx/json").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a failed create leaves nothing"
    );
}

#[tokio::test]
async fn image_content_is_copied_into_empty_volumes_once() {
    let h = harness();
    h.runtime.set_file("/srv/www/index.html", "hello");
    let first = h.create("one", json!({"Binds": ["www:/srv/www"]})).await;
    assert_eq!(
        h.runtime.copied(),
        [(
            first.clone(),
            "/srv/www".to_owned(),
            "/volumes/www".to_owned()
        )]
    );
    // The volume has content now; `nocopy` and paths without content copy nothing.
    h.create("two", json!({"Binds": ["www:/srv/www"]})).await;
    h.create(
        "three",
        json!({"Binds": ["other:/srv/www:nocopy", "empty:/empty"]}),
    )
    .await;
    assert_eq!(h.runtime.copied().len(), 1);
}

#[tokio::test]
async fn containers_filter_by_volume() {
    let h = harness();
    h.create("with", json!({"Binds": ["data:/data"]})).await;
    h.create("without", json!({})).await;
    for filter in ["data", "/data"] {
        let (status, list) = h
            .get(&format!(
                "/containers/json?all=1&filters={{\"volume\":[\"{filter}\"]}}"
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let names: Vec<&str> = list
            .as_array()
            .expect("list")
            .iter()
            .map(|c| c["Names"][0].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["/with"]);
        assert_eq!(list[0]["Mounts"][0]["Name"], "data");
    }
}

/// Moby's `TestRunMountVolumeSubdir` on the API side: the OCI spec never names the joined path,
/// the guest mounts each subpath for the time the task is created, and what the guest reports
/// keeps Moby's messages and status codes apart from engine failures.
#[tokio::test]
async fn volume_subpaths_are_mounted_by_the_guest_at_start() {
    use crate::volumes::runtime::SubpathError;

    let h = harness();
    let subpath = |subpath: &str| {
        json!({"Image": "alpine", "Cmd": ["ls", "/volume"], "HostConfig": {"Mounts": [{
            "Type": "volume", "Source": "data", "Target": "/volume",
            "VolumeOptions": {"Subpath": subpath}}]}})
    };
    let id = h
        .try_create("good", subpath("hack/good"))
        .await
        .expect("created");
    assert_eq!(
        h.oci_mounts(&id),
        [json!({"destination": "/volume", "type": "bind",
                "source": format!("/run/hafen-subpaths/{id}/0"), "options": ["rbind"]})]
    );
    // Mounted once at create for copy-up (nothing to copy here), and around the start.
    let mount = format!("mount {id} 0:/volumes/data:hack/good");
    assert_eq!(
        h.runtime.subpath_log(),
        [mount.clone(), format!("unmount {id}")]
    );
    let (status, body) = h.post(&format!("/containers/{id}/start"), &json!({})).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        h.runtime.subpath_log()[2..],
        [mount, format!("start {id}"), format!("unmount {id}")]
    );
    let (_, inspect) = h.get(&format!("/containers/{id}/json")).await;
    assert_eq!(inspect["Mounts"][0]["Source"], "/volumes/data");

    // `relative with backtracks` fails at create, as in Moby.
    let (status, refused) = h
        .try_create("backtracks", subpath("../../../../../../etc/passwd"))
        .await
        .expect_err("refused");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        refused.contains("subpath must be a relative path within the volume"),
        "{refused}"
    );

    // `not existing`, `mount link` and `mount link link` fail at start, with Moby's errors.
    let cases = [
        (
            "missing",
            "not-existing-path",
            SubpathError::NotAccessible(
                "cannot access path /volumes/data/not-existing-path: no such file or directory"
                    .to_owned(),
            ),
            StatusCode::NOT_FOUND,
            "cannot access path ",
        ),
        (
            "root",
            "hack/root",
            SubpathError::EscapesBase(
                "path concatenation escapes the base directory, base: /volumes/data, \
                 subpath: hack/root"
                    .to_owned(),
            ),
            StatusCode::BAD_REQUEST,
            "path concatenation escapes the base directory",
        ),
        (
            "engine",
            "engine",
            SubpathError::Failed("bind-mounting a subpath failed: EPERM".to_owned()),
            StatusCode::INTERNAL_SERVER_ERROR,
            "bind-mounting a subpath failed",
        ),
    ];
    for (name, path, error, expected, wording) in cases {
        // Set after create: an engine failure during copy-up fails the create instead.
        let id = h.try_create(name, subpath(path)).await.expect("created");
        h.runtime.fail_subpath(path, error);
        let before = h.runtime.subpath_log().len();
        let (status, body) = h.post(&format!("/containers/{id}/start"), &json!({})).await;
        assert_eq!(status, expected, "{name}: {body}");
        assert!(message(&body).contains(wording), "{name}: {body}");
        // The guest checks every subpath before mounting one; after an engine failure the
        // host unmounts whatever it may have left.
        let mut expected_log = vec![format!("mount {id} 0:/volumes/data:{path}")];
        if name == "engine" {
            expected_log.push(format!("unmount {id}"));
        }
        assert_eq!(
            h.runtime.subpath_log()[before..],
            expected_log,
            "{name}: no task without its subpaths"
        );
        let (_, inspect) = h.get(&format!("/containers/{id}/json")).await;
        assert_eq!(inspect["State"]["Running"], false, "{name}");
    }
}

/// `VOLUME` content is copied into a subpath only through the guest's mount of it; a subpath
/// that is missing or leads out of the volume is skipped at create and reported at start.
#[tokio::test]
async fn image_content_is_copied_into_subpaths_through_their_mount() {
    use crate::volumes::runtime::SubpathError;

    let h = harness();
    h.runtime.set_file("/bin/busybox", "binary");
    let body = |subpath: &str| {
        json!({"Image": "alpine", "Cmd": ["ls"], "HostConfig": {"Mounts": [{
            "Type": "volume", "Source": "data", "Target": "/bin",
            "VolumeOptions": {"Subpath": subpath}}]}})
    };
    let id = h.try_create("copy", body("bin")).await.expect("created");
    assert_eq!(
        h.runtime.copied(),
        [(
            id.clone(),
            "/bin".to_owned(),
            format!("/run/hafen-subpaths/{id}/0")
        )]
    );
    assert_eq!(
        h.runtime.subpath_log(),
        [
            format!("mount {id} 0:/volumes/data:bin"),
            format!("unmount {id}")
        ]
    );
    h.runtime.fail_subpath(
        "hack/root",
        SubpathError::EscapesBase("path concatenation escapes the base directory".to_owned()),
    );
    h.try_create("escape", body("hack/root"))
        .await
        .expect("created, as in Moby");
    assert_eq!(
        h.runtime.copied().len(),
        1,
        "nothing copied out of the volume"
    );
}

/// Moby's `TestMountIntoProc` and `TestMountIntoSys`: runc refuses mounts inside `/proc` when
/// the container starts, mounts below `/sys` are fine.
#[tokio::test]
async fn mounts_inside_proc_fail_at_start() {
    let h = harness();
    let id = h
        .try_create(
            "proc",
            json!({"Image": "alpine", "Cmd": ["true"], "Volumes": {"/proc//sys": {}}}),
        )
        .await
        .expect("created, as in Moby");
    let (status, body) = h.post(&format!("/containers/{id}/start"), &json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        message(&body),
        "\"/proc/sys\" cannot be mounted because it is inside /proc"
    );
    let id = h
        .try_create(
            "sys",
            json!({"Image": "alpine", "Cmd": ["true"], "Volumes": {"/sys/fs/cgroup": {}}}),
        )
        .await
        .expect("created");
    let (status, body) = h.post(&format!("/containers/{id}/start"), &json!({})).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// A volume with its own file system (`type`/`device`/`o`) is not a guest directory the guest
/// could resolve a subpath in; Hafen refuses rather than mounting the whole volume.
#[tokio::test]
async fn subpaths_of_volumes_with_driver_options_are_refused() {
    let h = harness();
    let (status, body) = h
        .post(
            "/volumes/create",
            &json!({"Name": "fast", "DriverOpts": {"type": "tmpfs", "device": "tmpfs"}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, refused) = h
        .try_create(
            "fast",
            json!({"Image": "alpine", "HostConfig": {"Mounts": [{"Type": "volume",
                "Source": "fast", "Target": "/v", "VolumeOptions": {"Subpath": "a"}}]}}),
        )
        .await
        .expect_err("refused");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(refused.contains("Subpath"), "{refused}");
}

/// Removing a container with subpaths unmounts what a stopped daemon may have left mounted for
/// it, and a reconcile unmounts every leftover; a container without subpaths asks for nothing.
#[tokio::test]
async fn leftover_subpath_mounts_are_unmounted_at_rm_and_reconcile() {
    let h = harness();
    let id = h
        .try_create(
            "sub",
            json!({"Image": "alpine", "HostConfig": {"Mounts": [{
                "Type": "volume", "Source": "data", "Target": "/volume",
                "VolumeOptions": {"Subpath": "dir"}}]}}),
        )
        .await
        .expect("created");
    let plain = h
        .try_create(
            "plain",
            json!({"Image": "alpine", "HostConfig": {"Mounts": [{
                "Type": "volume", "Source": "data", "Target": "/volume"}]}}),
        )
        .await
        .expect("created");
    let before = h.runtime.subpath_log().len();
    h.api.reconcile().await.expect("reconciled");
    assert_eq!(h.runtime.subpath_log()[before..], ["unmount all"]);

    let (status, body) = h.delete(&format!("/containers/{plain}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = h.delete(&format!("/containers/{id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        h.runtime.subpath_log()[before + 1..],
        [format!("unmount {id}")]
    );
}

/// Mounted subpaths are unmounted when the operation that mounted them is cancelled (its guard
/// dropped), and the sweep of leftovers waits for the operations that still use some.
#[tokio::test]
async fn subpath_mounts_end_with_their_operation() {
    use crate::volumes::Volumes;
    use crate::volumes::mounts::{Backing, MountPoint, MountType};
    use hafen_core::events::EventBus;
    use std::sync::Arc;

    let runtime = FakeRuntime::default();
    let volumes = Arc::new(Volumes::new(Arc::new(runtime.clone()), EventBus::new()));
    let point = MountPoint {
        kind: MountType::Volume,
        name: "data".to_owned(),
        source: "/volumes/data".to_owned(),
        destination: "/volume".to_owned(),
        driver: "local".to_owned(),
        mode: "z".to_owned(),
        rw: true,
        propagation: String::new(),
        named: true,
        copy_data: false,
        non_recursive: false,
        create_source: false,
        subpath: "dir".to_owned(),
        driver_options: std::collections::BTreeMap::new(),
        labels: std::collections::BTreeMap::new(),
        tmpfs_options: String::new(),
        shown: true,
        backing: Backing::Path("/volumes/data".to_owned()),
    };
    let points = [point];

    let mounted = volumes
        .mount_subpaths("c1", &points, 0)
        .await
        .expect("mounted");
    let sweep = tokio::spawn({
        let volumes = Arc::clone(&volumes);
        async move { volumes.unmount_stale_subpaths().await }
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        runtime.subpath_log(),
        ["mount c1 0:/volumes/data:dir"],
        "the sweep waits for the mounts in use"
    );
    drop(mounted);
    sweep.await.expect("swept");
    assert_eq!(
        runtime.subpath_log(),
        ["mount c1 0:/volumes/data:dir", "unmount c1", "unmount all"],
        "a dropped guard unmounts before the sweep runs"
    );

    // Released explicitly, it unmounts once; no subpaths, nothing is asked of the guest.
    let mounted = volumes
        .mount_subpaths("c2", &points, 3)
        .await
        .expect("mounted");
    mounted.release().await;
    let mut plain = points[0].clone();
    plain.subpath.clear();
    volumes
        .mount_subpaths("c3", &[plain], 0)
        .await
        .expect("nothing to mount")
        .release()
        .await;
    assert_eq!(
        runtime.subpath_log()[3..],
        ["mount c2 3:/volumes/data:dir", "unmount c2"]
    );
}
