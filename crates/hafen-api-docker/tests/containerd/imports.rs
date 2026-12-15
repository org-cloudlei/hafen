//! `docker import` in the VM: the self-test image's root file system (its one layer, a plain
//! tar) imported as new images through `POST /images/create?fromSrc=…` with
//! [`ContainerdImages`](hafen_api_docker::containerd::images::ContainerdImages): from the
//! request body as it is and gzip-compressed, and from an HTTP URL; with `--change` and
//! `--message`, named and dangling; then containers run from them.

use std::io::Write as _;

use http_body_util::BodyExt as _;
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

use super::{TestApi, call, inspect};
use hafen_api_docker::{ApiRequest, Upload};

/// The tar's entries by name (ustar, as the self-test image is written).
fn tar_files(tar: &[u8]) -> Vec<(String, &[u8])> {
    let mut files = Vec::new();
    let mut at = 0;
    while at + 512 <= tar.len() && tar[at..at + 512].iter().any(|&b| b != 0) {
        let header = &tar[at..at + 512];
        let name = String::from_utf8_lossy(&header[..100])
            .trim_end_matches('\0')
            .to_owned();
        let size = usize::from_str_radix(
            String::from_utf8_lossy(&header[124..135]).trim_matches(['\0', ' ']),
            8,
        )
        .expect("octal size");
        files.push((name, &tar[at + 512..at + 512 + size]));
        at += 512 + size.div_ceil(512) * 512;
    }
    files
}

/// The first layer of the OCI image tar `image` and its digest (an uncompressed layer: also its
/// diff ID).
pub(super) fn rootfs_of(image: &[u8]) -> (Vec<u8>, String) {
    let files = tar_files(image);
    let blob = |digest: &str| {
        let name = format!("blobs/sha256/{}", digest.trim_start_matches("sha256:"));
        files
            .iter()
            .find_map(|(n, data)| (*n == name).then_some(*data))
            .unwrap_or_else(|| panic!("no {name} in the image"))
    };
    let index: Value = serde_json::from_slice(
        files
            .iter()
            .find(|(n, _)| n == "index.json")
            .expect("index.json")
            .1,
    )
    .expect("index");
    let manifest: Value = serde_json::from_slice(blob(
        index["manifests"][0]["digest"].as_str().expect("digest"),
    ))
    .expect("manifest");
    let layer = manifest["layers"][0]["digest"]
        .as_str()
        .expect("layer")
        .to_owned();
    (blob(&layer).to_vec(), layer)
}

/// Percent-encodes a query value.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `POST /images/create` with `query` and `body` sent in chunks, as the server streams it.
async fn create(api: &TestApi, query: &[(&str, &str)], body: Vec<u8>) -> (StatusCode, String) {
    let (sender, receiver) = mpsc::channel(4);
    tokio::spawn(async move {
        for chunk in body.chunks(48 << 10) {
            if sender
                .send(Ok(Bytes::copy_from_slice(chunk)))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let query: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{k}={}", encode(v)))
        .collect();
    let mut request = ApiRequest::new(
        Method::POST,
        &format!("/v1.51/images/create?{}", query.join("&")),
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

/// The image ID an import printed (its last message), or a panic with the output.
fn imported_id(status: StatusCode, output: &str) -> String {
    assert_eq!(status, StatusCode::OK, "{output}");
    let last: Value = serde_json::from_str(output.trim_end().lines().last().unwrap_or_default())
        .unwrap_or_else(|_| panic!("JSON lines: {output}"));
    let id = last["status"].as_str().unwrap_or_default();
    assert!(id.starts_with("sha256:"), "{output}");
    id.to_owned()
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

/// Runs a container of `image` (its own command if `cmd` is null) and returns the exit code.
async fn run(api: &TestApi, name: &str, image: &str, cmd: Value) -> i64 {
    let mut config = json!({"Image": image});
    if !cmd.is_null() {
        config["Cmd"] = cmd;
    }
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
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, &format!("/containers/{name}/start")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "start {name}: {body}");
    let (status, body) = call(
        api,
        ApiRequest::new(Method::POST, &format!("/containers/{name}/wait")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        inspect(api, name).await["Image"],
        image_id(api, image).await
    );
    let (status, _) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/containers/{name}")),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    body["StatusCode"].as_i64().expect("StatusCode")
}

async fn image_id(api: &TestApi, name: &str) -> Value {
    image(api, name).await["Id"].clone()
}

/// Serves `body` once per connection over HTTP on the loopback; returns the URL.
async fn serve(body: Vec<u8>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });
    format!("http://{address}/rootfs.tar")
}

const CHANGES: [&str; 5] = [
    "ENV GREETING=hello",
    r#"CMD ["/bin/sh", "-c", "test \"$GREETING\" = hello && test \"$PWD\" = /tmp && exit 7"]"#,
    // A relative WORKDIR is resolved against the one before (the rootfs has no /srv: hafen,
    // unlike Moby, does not create a missing working directory yet).
    "WORKDIR /",
    "WORKDIR tmp",
    "LABEL org.example.origin=import",
];

pub(super) async fn imports(api: &TestApi, image_tar: &[u8]) {
    let (rootfs, diff_id) = rootfs_of(image_tar);
    let started = std::time::Instant::now();
    with_changes(api, &rootfs, &diff_id).await;
    compressed_and_downloaded(api, &rootfs, &diff_id).await;
    refused(api, &rootfs).await;
    for name in [
        "hafen.test/imported:plain",
        "hafen.test/imported:gzip",
        "hafen.test/imported:url",
    ] {
        let (status, body) = call(
            api,
            ApiRequest::new(Method::DELETE, &format!("/images/{name}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "rmi {name}: {body}");
    }
    eprintln!("docker import checks took {:?}", started.elapsed());
}

/// From the request body as it is, with changes and a message; runs its command.
async fn with_changes(api: &TestApi, rootfs: &[u8], diff_id: &str) {
    let started = std::time::Instant::now();
    let mut query = vec![
        ("fromSrc", "-"),
        ("repo", "hafen.test/imported:plain"),
        ("message", "from the VM test"),
    ];
    query.extend(CHANGES.iter().map(|&c| ("changes", c)));
    let (status, output) = create(api, &query, rootfs.to_vec()).await;
    let plain = imported_id(status, &output);
    eprintln!(
        "imported {} bytes of root file system in {:?}",
        rootfs.len(),
        started.elapsed()
    );
    let inspected = image(api, "hafen.test/imported:plain").await;
    assert_eq!(inspected["Id"], plain.as_str(), "{inspected}");
    assert_eq!(inspected["RepoTags"], json!(["hafen.test/imported:plain"]));
    assert_eq!(inspected["Comment"], "from the VM test");
    assert_eq!(inspected["Architecture"], "arm64");
    assert_eq!(inspected["Variant"], "v8");
    assert_eq!(
        inspected["RootFS"]["Layers"],
        json!([diff_id]),
        "{inspected}"
    );
    let config = &inspected["Config"];
    assert_eq!(config["Env"], json!(["GREETING=hello"]));
    assert_eq!(config["WorkingDir"], "/tmp");
    assert_eq!(config["Labels"], json!({"org.example.origin": "import"}));
    // Listed with its unpacked size: the snapshot counts as the image's.
    let (_, list) = call(api, ApiRequest::new(Method::GET, "/images/json")).await;
    let listed = list
        .as_array()
        .expect("array")
        .iter()
        .find(|i| i["Id"] == plain.as_str())
        .unwrap_or_else(|| panic!("not listed: {list}"));
    let unpacked = listed["Manifests"][0]["ImageData"]["Size"]["Unpacked"]
        .as_i64()
        .unwrap_or_default();
    assert!(unpacked > 0, "{listed}");
    // Its command runs with the changed environment and working directory.
    assert_eq!(
        run(api, "imported", "hafen.test/imported:plain", Value::Null).await,
        7
    );
}

/// gzip-compressed (kept as it is, the same layer once decompressed), and from a URL.
async fn compressed_and_downloaded(api: &TestApi, rootfs: &[u8], diff_id: &str) {
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(rootfs).expect("compress");
    let gzip = gzip.finish().expect("compress");
    let (status, output) = create(
        api,
        &[("fromSrc", "-"), ("repo", "hafen.test/imported:gzip")],
        gzip,
    )
    .await;
    let gzipped = imported_id(status, &output);
    let inspected = image(api, &gzipped).await;
    assert_eq!(inspected["RootFS"]["Layers"], json!([diff_id]));
    assert_eq!(inspected["Comment"], "Imported from -");
    assert_eq!(
        run(
            api,
            "gzipped",
            "hafen.test/imported:gzip",
            json!(["/bin/sh", "-c", "test -x /bin/sh && exit 3"])
        )
        .await,
        3
    );

    // From a URL the daemon downloads.
    let url = serve(rootfs.to_vec()).await;
    let (status, output) = create(
        api,
        &[("fromSrc", &url), ("repo", "hafen.test/imported:url")],
        Vec::new(),
    )
    .await;
    let downloaded = imported_id(status, &output);
    assert!(
        output.contains(&format!("Downloading from {url}")),
        "{output}"
    );
    let inspected = image(api, &downloaded).await;
    assert_eq!(inspected["Comment"], format!("Imported from {url}"));
    assert_eq!(inspected["RootFS"]["Layers"], json!([diff_id]));
}

/// Refused before anything is stored: an invalid change; an archive that is not a tar. Without a
/// name the image is dangling.
async fn refused(api: &TestApi, rootfs: &[u8]) {
    let (status, output) = create(
        api,
        &[("fromSrc", "-"), ("changes", "RUN true")],
        rootfs.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{output}");
    assert!(
        output.contains("run is not a valid change command"),
        "{output}"
    );
    let (status, output) = create(
        api,
        &[("fromSrc", "-"), ("repo", "hafen.test/imported:broken")],
        b"this is not a tar archive".repeat(100),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{output}");
    let (status, _) = call(
        api,
        ApiRequest::new(Method::GET, "/images/hafen.test/imported:broken/json"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, output) = create(api, &[("fromSrc", "-")], rootfs.to_vec()).await;
    let dangling = imported_id(status, &output);
    let inspected = image(api, &dangling).await;
    assert_eq!(inspected["RepoTags"], json!([]), "{inspected}");
    let (status, body) = call(
        api,
        ApiRequest::new(Method::DELETE, &format!("/images/{dangling}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rmi {dangling}: {body}");
}
