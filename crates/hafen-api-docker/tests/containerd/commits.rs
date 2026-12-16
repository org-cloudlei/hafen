//! `docker commit` in the VM, on containerd's real differ and snapshotter: Moby's
//! `TestDockerCLICommitSuite` cases (a new file, hard links, a volume and a tmpfs left out,
//! `--change`, labels), a running container paused for the commit and running again, one paused
//! before that stays paused, `pause=false`, an unchanged container (no new layer), and
//! `TestSaveRepoWithMultipleImages` (two commits saved with their repository).

use std::time::Duration;

use hafen_containerd::Containerd;
use hafen_containerd::services::tasks::v1::{GetRequest, PauseTaskRequest, ResumeTaskRequest};
use hafen_containerd::v1::types::Status as TaskStatus;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::imports::tar_files;
use super::{IMAGE, TestApi, call, create, inspect, post, raw_body, remove};
use hafen_api_docker::ApiRequest;

async fn commit(api: &TestApi, query: &str) -> String {
    let mut request = ApiRequest::new(Method::POST, &format!("/v1.51/commit?{query}"));
    request.content_type = Some("application/json".to_owned());
    request.body = "null".into();
    let (status, body) = call(api, request).await;
    assert_eq!(status, StatusCode::CREATED, "commit {query}: {body}");
    body["Id"].as_str().expect("Id").to_owned()
}

async fn image(api: &TestApi, name: &str) -> Value {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::GET, &format!("/images/{name}/json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

/// Runs `script` in a new container of `image` to its end, removes it; the exit code.
async fn check(api: &TestApi, name: &str, image: &str, script: &str) -> i64 {
    create(
        api,
        name,
        json!({"Image": image, "Cmd": ["/bin/sh", "-c", script]}),
    )
    .await;
    assert_eq!(
        post(api, &format!("/containers/{name}/start")).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, waited) = post(api, &format!("/containers/{name}/wait")).await;
    remove(api, name).await;
    waited["StatusCode"].as_i64().expect("StatusCode")
}

async fn rmi(api: &TestApi, name: &str) {
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/images/{name}?force=1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rmi {name}: {body}");
}

async fn task_status(containerd: &Containerd, id: &str) -> i32 {
    containerd
        .tasks()
        .get(GetRequest {
            container_id: id.to_owned(),
            exec_id: String::new(),
        })
        .await
        .expect("task")
        .into_inner()
        .process
        .expect("process")
        .status
}

fn layers(image: &Value) -> Vec<Value> {
    image["RootFS"]["Layers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

pub(super) async fn commits(api: &TestApi, containerd: &Containerd) {
    let parent = layers(&image(api, IMAGE).await);
    stopped(api, &parent).await;
    running(api, containerd).await;
    unchanged(api, &parent).await;
    save_repository(api).await;
}

/// `TestCommitNewFile`, `TestCommitHardlink`, `TestCommitChange`: an exited container's file
/// and hard links are in the image, a volume's and a tmpfs's data are not, and the changes are
/// in its config.
async fn stopped(api: &TestApi, parent: &[Value]) {
    let script = "echo koye > /foo && touch /file1 && ln /file1 /file2 \
                  && echo volume > /data/v && echo tmp > /scratch/t";
    create(
        api,
        "committer",
        json!({
            "Cmd": ["/bin/sh", "-c", script],
            "Labels": {"some": "label"},
            "HostConfig": {
                "Binds": ["vmtest-commit:/data"],
                "Tmpfs": {"/scratch": ""},
            },
        }),
    )
    .await;
    assert_eq!(
        post(api, "/containers/committer/start").await.0,
        StatusCode::NO_CONTENT
    );
    let (_, waited) = post(api, "/containers/committer/wait").await;
    assert_eq!(waited["StatusCode"], 0, "{waited}");

    let changes = [
        "EXPOSE 8080",
        "ENV DEBUG true",
        "ENV PATH /foo:$PATH",
        "LABEL some label2",
        "WORKDIR /opt",
        "VOLUME /var/lib/docker",
    ]
    .iter()
    .map(|c| {
        format!(
            "changes={}",
            c.replace(' ', "%20")
                .replace('$', "%24")
                .replace(':', "%3A")
        )
    })
    .collect::<Vec<_>>()
    .join("&");
    let id = commit(
        api,
        &format!(
            "container=committer&repo=hafen.test/committed&tag=1&author=vm%20test&comment=first&{changes}"
        ),
    )
    .await;
    let committed = image(api, "hafen.test/committed:1").await;
    assert_eq!(committed["Id"], id.as_str());
    assert_eq!(committed["RepoTags"], json!(["hafen.test/committed:1"]));
    assert_eq!(committed["Comment"], "first");
    assert_eq!(committed["Author"], "vm test");
    let committed_layers = layers(&committed);
    assert_eq!(committed_layers.len(), parent.len() + 1, "{committed}");
    assert_eq!(
        &committed_layers[..parent.len()],
        parent,
        "the parent's layers stay"
    );
    let config = &committed["Config"];
    assert_eq!(config["ExposedPorts"], json!({"8080/tcp": {}}));
    assert_eq!(config["Labels"]["some"], "label2");
    assert_eq!(config["WorkingDir"], "/opt");
    assert_eq!(config["Volumes"], json!({"/var/lib/docker": {}}));
    let env = config["Env"].as_array().expect("Env");
    assert!(env.iter().any(|e| e == "DEBUG=true"), "{env:?}");
    assert!(
        env.iter()
            .any(|e| e.as_str().is_some_and(|e| e.starts_with("PATH=/foo:/"))),
        "{env:?}"
    );
    // The container keeps its own labels.
    assert_eq!(
        inspect(api, "committer").await["Config"]["Labels"]["some"],
        "label"
    );

    let script = "test \"$(cat /foo)\" = koye || exit 1; \
                  test \"$(stat -c %i /file1)\" = \"$(stat -c %i /file2)\" || exit 2; \
                  test ! -e /data/v || exit 3; test ! -e /scratch/t || exit 4; \
                  test \"$DEBUG\" = true || exit 5; test \"$(pwd)\" = /opt || exit 6";
    assert_eq!(
        check(api, "from-commit", "hafen.test/committed:1", script).await,
        0
    );
    remove(api, "committer").await;
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, "/volumes/vmtest-commit"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    rmi(api, "hafen.test/committed:1").await;
}

/// A running container is paused for the commit and runs again afterwards; one paused before
/// stays paused (`TestCommitPausedContainer`); `pause=false` commits it running.
async fn running(api: &TestApi, containerd: &Containerd) {
    let id = create(
        api,
        "busy",
        json!({"Cmd": ["/bin/sh", "-c", "echo up > /running && exec sleep 600"]}),
    )
    .await;
    assert_eq!(
        post(api, "/containers/busy/start").await.0,
        StatusCode::NO_CONTENT
    );
    // The file is written right after the start.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let first = commit(api, "container=busy&repo=hafen.test/busy&tag=paused").await;
    assert_eq!(
        task_status(containerd, &id).await,
        TaskStatus::Running as i32
    );
    assert_eq!(inspect(api, "busy").await["State"]["Running"], true);
    assert_eq!(
        check(api, "from-busy", &first, "test \"$(cat /running)\" = up").await,
        0
    );

    let second = commit(api, "container=busy&pause=0").await;
    assert_ne!(first, second);
    assert_eq!(
        task_status(containerd, &id).await,
        TaskStatus::Running as i32
    );
    // Dangling: no name.
    assert_eq!(image(api, &second).await["RepoTags"], json!([]));

    containerd
        .tasks()
        .pause(PauseTaskRequest {
            container_id: id.clone(),
        })
        .await
        .expect("pause");
    commit(api, "container=busy").await;
    assert_eq!(
        task_status(containerd, &id).await,
        TaskStatus::Paused as i32,
        "a paused container stays paused"
    );
    containerd
        .tasks()
        .resume(ResumeTaskRequest {
            container_id: id.clone(),
        })
        .await
        .expect("resume");
    remove(api, "busy").await;
    for image in ["hafen.test/busy:paused", &second] {
        rmi(api, image).await;
    }
}

/// A container that changed nothing (never started): the parent's layers, no new one.
async fn unchanged(api: &TestApi, parent: &[Value]) {
    create(api, "untouched", json!({"Cmd": ["true"]})).await;
    let id = commit(api, "container=untouched&changes=ENV%20PATH%3D/bin").await;
    let committed = image(api, &id).await;
    assert_eq!(layers(&committed), parent, "{committed}");
    // TestCommitInheritsEnv: the change replaces the variable.
    assert_eq!(committed["Config"]["Env"], json!(["PATH=/bin"]));
    remove(api, "untouched").await;
    rmi(api, &id).await;
}

/// `TestSaveRepoWithMultipleImages`: two commits into one repository are saved together with
/// the image they were made from; each image's manifest is a blob of the archive.
async fn save_repository(api: &TestApi) {
    let mut ids = Vec::new();
    for tag in ["foo", "bar"] {
        create(api, "maker", json!({"Cmd": ["true"]})).await;
        ids.push(
            commit(
                api,
                &format!("container=maker&repo=hafen.test/multi&tag={tag}"),
            )
            .await,
        );
        remove(api, "maker").await;
    }
    let parent = image(api, IMAGE).await["Id"]
        .as_str()
        .expect("Id")
        .to_owned();
    let tar = raw_body(
        api,
        &format!("/images/get?names=hafen.test/multi&names={IMAGE}"),
    )
    .await;
    let files = tar_files(&tar);
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    for id in ids.iter().chain(std::iter::once(&parent)) {
        let blob = format!("blobs/sha256/{}", id.trim_start_matches("sha256:"));
        assert!(names.contains(&blob.as_str()), "{blob} not in {names:?}");
    }
    let manifest = files
        .iter()
        .find(|(name, _)| name == "manifest.json")
        .map(|(_, content)| String::from_utf8_lossy(content).into_owned())
        .expect("manifest.json");
    for tag in ["hafen.test/multi:foo", "hafen.test/multi:bar"] {
        assert!(manifest.contains(tag), "{tag} not in {manifest}");
    }
    for tag in ["hafen.test/multi:foo", "hafen.test/multi:bar"] {
        rmi(api, tag).await;
    }
}
