//! `docker export` in the VM: the guest streams a container's snapshot (`EXPORT_PORT`) for
//! created, running and stopped containers; volumes, tmpfs and bind mounts stay out of the
//! archive; links, modes and contents survive an export → `docker import` → run round trip; a
//! client that leaves stops the guest's export, so the container can be removed at once.

use std::time::{Duration, Instant};

use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{TestApi, call, post, remove};
use hafen_api_docker::{ApiRequest, Upload};

/// One tar entry: name, type flag, mode, link target, content.
type Entry = (String, u8, u32, String, Vec<u8>);

fn text(field: &[u8]) -> String {
    String::from_utf8_lossy(field)
        .trim_end_matches(['\0', ' '])
        .to_owned()
}

fn octal(field: &[u8]) -> u64 {
    u64::from_str_radix(text(field).trim_start_matches(' '), 8).expect("octal field")
}

/// The entries of an archive written by the guest (USTAR, PAX for long names), checking its
/// structure and end marker.
fn entries(tar: &[u8]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut at = 0;
    let mut long_name = None;
    loop {
        let header = &tar[at..at + 512];
        if header.iter().all(|&b| b == 0) {
            assert_eq!(tar.len(), at + 1024, "two zero blocks end the archive");
            return entries;
        }
        let size = usize::try_from(octal(&header[124..136])).expect("size");
        let content = tar[at + 512..at + 512 + size].to_vec();
        at += 512 + size.div_ceil(512) * 512;
        if header[156] == b'x' {
            let records = String::from_utf8_lossy(&content).into_owned();
            long_name = records
                .lines()
                .find_map(|line| line.split_once(" path=").map(|(_, path)| path.to_owned()));
            continue;
        }
        let prefix = text(&header[345..500]);
        let name = long_name.take().unwrap_or_else(|| {
            let name = text(&header[..100]);
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        });
        let mode = u32::try_from(octal(&header[100..108])).expect("mode");
        entries.push((name, header[156], mode, text(&header[157..257]), content));
    }
}

fn find<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
    entries
        .iter()
        .find(|entry| entry.0 == name)
        .unwrap_or_else(|| panic!("{name} not in the archive"))
}

async fn export(api: &TestApi, name: &str) -> Vec<u8> {
    let response = api
        .handle(ApiRequest::new(
            Method::GET,
            &format!("/v1.51/containers/{name}/export"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "export {name}");
    assert_eq!(response.headers()["content-type"], "application/x-tar");
    response
        .into_body()
        .collect()
        .await
        .expect("the whole archive")
        .to_bytes()
        .to_vec()
}

async fn create(api: &TestApi, name: &str, config: Value) {
    let (status, body) = call(
        api,
        ApiRequest::new(
            Method::POST,
            &format!("/v1.51/containers/create?name={name}"),
        )
        .json(&config),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create {name}: {body}");
}

/// Writes files of every kind, then exits; a named volume, a tmpfs and a Mac directory are
/// mounted and written too.
const SCRIPT: &str = "set -e
echo exported > /marker
ln /marker /hard
ln -s marker /sym
ln -s /etc/shadow-is-not-followed /escape
mkdir -p /deep/er && echo deep > /deep/er/file && chmod 0640 /deep/er/file
mkdir /sticky && chmod 1777 /sticky
mkfifo /fifo
chmod 4755 /marker
echo volume-secret > /vol/secret
echo tmpfs-secret > /scratch/secret
echo bind-secret > /mac/secret";

pub(super) async fn exports(api: &TestApi) {
    let started = Instant::now();
    // Created, never started: the image's files.
    create(api, "exp-created", json!({"Image": super::IMAGE})).await;
    let created = entries(&export(api, "exp-created").await);
    assert!(created.iter().any(|e| e.0 == "bin/busybox" && e.1 == b'0'));
    remove(api, "exp-created").await;
    stopped_and_imported(api).await;
    running_and_left(api).await;
    eprintln!("docker export checks took {:?}", started.elapsed());
}

/// A stopped container that wrote files of every kind and into its mounts: the archive's
/// entries, what stays out of it, and the image `docker import` makes of it.
async fn stopped_and_imported(api: &TestApi) {
    let mac = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME"))
        .join(".hafen")
        .join(format!("vm-test-export-{}", std::process::id()));
    std::fs::create_dir_all(&mac).expect("create the bind directory");
    create(
        api,
        "exp-stopped",
        json!({"Image": super::IMAGE, "Cmd": ["/bin/sh", "-c", SCRIPT], "HostConfig": {
            "Binds": ["exp-volume:/vol", format!("{}:/mac", mac.display())],
            "Tmpfs": {"/scratch": ""},
        }}),
    )
    .await;
    let (status, body) = post(api, "/containers/exp-stopped/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, waited) = post(api, "/containers/exp-stopped/wait").await;
    assert_eq!(waited["StatusCode"], 0, "{waited}");
    let tar = export(api, "exp-stopped").await;
    let stopped = entries(&tar);
    // Walk order: byte order of names, directories before their entries.
    let names: Vec<&str> = stopped.iter().map(|e| e.0.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_by_key(|name| name.trim_end_matches('/').split('/').collect::<Vec<_>>());
    assert_eq!(names, sorted);
    assert!(
        !names
            .iter()
            .any(|n| n.is_empty() || *n == "./" || n.starts_with('/'))
    );
    // The first name of the hard-linked file holds the content, the other links to it.
    assert_eq!(find(&stopped, "hard").1, b'0');
    assert_eq!(find(&stopped, "hard").2, 0o4755);
    assert_eq!(find(&stopped, "hard").4, b"exported\n");
    let marker = find(&stopped, "marker");
    assert_eq!((marker.1, marker.3.as_str()), (b'1', "hard"));
    assert_eq!(find(&stopped, "sym").3, "marker");
    assert_eq!(find(&stopped, "escape").3, "/etc/shadow-is-not-followed");
    assert_eq!(find(&stopped, "deep/er/file").2, 0o640);
    assert_eq!(find(&stopped, "deep/er/file").4, b"deep\n");
    assert_eq!(find(&stopped, "sticky/").2, 0o1777);
    assert_eq!(find(&stopped, "fifo").1, b'6');
    // Mount points are there, empty; what was mounted on them is not.
    for point in ["vol/", "scratch/", "mac/"] {
        assert_eq!(find(&stopped, point).1, b'5', "{point}");
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with(point) && n.len() > point.len()),
            "{point} has entries: {names:?}"
        );
    }
    let window = |needle: &[u8]| tar.windows(needle.len()).any(|w| w == needle);
    for secret in [&b"volume-secret"[..], b"tmpfs-secret", b"bind-secret"] {
        assert!(
            !window(secret),
            "{} leaked",
            String::from_utf8_lossy(secret)
        );
    }
    assert_eq!(
        std::fs::read_to_string(mac.join("secret")).expect("written through the bind"),
        "bind-secret\n"
    );

    imported(api, tar).await;
    remove(api, "exp-stopped").await;
    let (status, body) = call(api, ApiRequest::new(Method::DELETE, "/volumes/exp-volume")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    std::fs::remove_dir_all(&mac).expect("remove the bind directory");
}

/// `docker export | docker import`, then a container of the image checks the files.
async fn imported(api: &TestApi, tar: Vec<u8>) {
    let (status, output) = import(api, tar).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    let code = run(
        api,
        "exp-imported",
        "hafen.test/exported:v1",
        "test \"$(cat /marker)\" = exported && test -L /sym && test \"$(cat /sym)\" = exported \
         && test -p /fifo && test -k /sticky && test -u /hard && test ! -e /vol/secret",
    )
    .await;
    assert_eq!(code, 0, "the imported root file system");
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, "/images/hafen.test/exported:v1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A running container: what its process wrote so far; then a client that leaves after the
/// first chunk.
async fn running_and_left(api: &TestApi) {
    create(
        api,
        "exp-running",
        json!({"Image": super::IMAGE,
               "Cmd": ["/bin/sh", "-c", "echo live > /live && exec sleep 600"]}),
    )
    .await;
    let (status, body) = post(api, "/containers/exp-running/start").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut live = None;
    for _ in 0..100 {
        let running = entries(&export(api, "exp-running").await);
        if let Some(entry) = running.iter().find(|e| e.0 == "live") {
            live = Some(entry.4.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(live.as_deref(), Some(&b"live\n"[..]));

    // A client that leaves after the first chunk: the guest stops and the removal (which
    // waits for running exports) goes through at once.
    let response = api
        .handle(ApiRequest::new(
            Method::GET,
            "/containers/exp-running/export",
        ))
        .await;
    let mut body = response.into_body();
    assert!(
        body.frame()
            .await
            .expect("a frame")
            .expect("data")
            .is_data()
    );
    drop(body);
    let removed = Instant::now();
    tokio::time::timeout(Duration::from_secs(20), remove(api, "exp-running"))
        .await
        .expect("removed after the export client left");
    eprintln!(
        "removed exp-running {:?} after its export client left",
        removed.elapsed()
    );
}

/// `docker import -` of `tar` as `hafen.test/exported:v1`.
async fn import(api: &TestApi, tar: Vec<u8>) -> (StatusCode, String) {
    let (sender, receiver) = mpsc::channel(4);
    tokio::spawn(async move {
        for chunk in tar.chunks(64 << 10) {
            if sender
                .send(Ok(Bytes::copy_from_slice(chunk)))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let mut request = ApiRequest::new(
        Method::POST,
        "/v1.51/images/create?fromSrc=-&repo=hafen.test/exported&tag=v1",
    );
    request.upload = Some(Upload::new(receiver));
    let response = api.handle(request).await;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("infallible")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Runs `script` in a container of `image`, removes it and returns the exit code.
async fn run(api: &TestApi, name: &str, image: &str, script: &str) -> i64 {
    create(
        api,
        name,
        json!({"Image": image, "Cmd": ["/bin/sh", "-c", script]}),
    )
    .await;
    let (status, body) = post(api, &format!("/containers/{name}/start")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "start {name}: {body}");
    let (status, body) = post(api, &format!("/containers/{name}/wait")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    remove(api, name).await;
    body["StatusCode"].as_i64().expect("StatusCode")
}
