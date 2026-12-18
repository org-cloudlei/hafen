//! A small, deterministic copy of the archive Docker Engine 29 writes for
//! `docker image save alpine:latest` on an arm64 host (#122): the registry's image index kept
//! intact, in its order (images, then their attestations, each attestation on `unknown/unknown`
//! and pointing to its image with `vnd.docker.reference.digest`), but only the arm64/v8 image
//! and its attestation in `blobs/`. The amd64 image and its attestation are named by the index
//! and absent, as in the reported archive. Layout and file order follow Docker's: directories,
//! blobs, `index.json`, `manifest.json`, `oci-layout`.
//!
//! The arm64 layer is a real gzip-compressed tar with one file, so the guest can unpack it.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;

use flate2::Compression;
use flate2::write::GzEncoder;
use hafen_api_docker::ImageStore as _;
use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::images::inspect::InspectOptions;
use hafen_api_docker::images::save::SaveRequest;
use hafen_api_docker::images::{ImageError, archive};
use hafen_containerd::Containerd;
use hafen_containerd::services::content::v1::InfoRequest;
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hyper::body::Bytes;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use tonic::Code;

/// The name the archive gives the image.
pub(crate) const NAME: &str = "hafen.test/partial:attested";
const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const IN_TOTO: &str = "application/vnd.in-toto+json";

/// `sha256:` digest of `bytes`.
pub(crate) fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold("sha256:".to_owned(), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("write to a String");
            hex
        })
}

fn descriptor(media_type: &str, bytes: &[u8]) -> Value {
    json!({"mediaType": media_type, "digest": digest(bytes), "size": bytes.len()})
}

/// The arm64 image: gzip-compressed layer, its diff ID, config and manifest.
fn image_blobs() -> (Vec<u8>, String, Vec<u8>, Vec<u8>) {
    // A gzip header without a name or time keeps the layer's digest fixed.
    let mut tar =
        archive::file("etc/hafen-122", b"partial index with attestations\n").expect("tar entry");
    tar.extend_from_slice(&archive::trailer());
    let diff_id = digest(&tar);
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&tar).expect("gzip");
    let layer = gzip.finish().expect("gzip");

    let config = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "variant": "v8",
        "os": "linux",
        "config": {"Cmd": ["/bin/sh"], "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]},
        "created": "2026-01-01T00:00:00Z",
        "history": [{"created": "2026-01-01T00:00:00Z", "created_by": "ADD hafen-122 /"}],
        "rootfs": {"type": "layers", "diff_ids": [diff_id]},
    }))
    .expect("config");
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST,
        "config": descriptor(CONFIG, &config),
        "layers": [descriptor(LAYER, &layer)],
    }))
    .expect("manifest");
    (layer, diff_id, config, manifest)
}

/// `BuildKit`'s attestation of it: an empty config and two in-toto statements; returns config,
/// statements and manifest.
fn attestation_blobs() -> (Vec<u8>, [Vec<u8>; 2], Vec<u8>) {
    let provenance = br#"{"_type":"https://in-toto.io/Statement/v0.1","predicateType":"https://slsa.dev/provenance/v0.2","subject":[]}"#.to_vec();
    let sbom = br#"{"_type":"https://in-toto.io/Statement/v0.1","predicateType":"https://spdx.dev/Document","subject":[]}"#.to_vec();
    let attestation_config = serde_json::to_vec(&json!({
        "architecture": "unknown",
        "os": "unknown",
        "config": {},
        "rootfs": {"type": "layers", "diff_ids": [digest(&provenance), digest(&sbom)]},
    }))
    .expect("attestation config");
    let statement = |bytes: &[u8], predicate: &str| {
        let mut d = descriptor(IN_TOTO, bytes);
        d["annotations"] = json!({"in-toto.io/predicate-type": predicate});
        d
    };
    let attestation = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST,
        "config": descriptor(CONFIG, &attestation_config),
        "layers": [
            statement(&provenance, "https://slsa.dev/provenance/v0.2"),
            statement(&sbom, "https://spdx.dev/Document"),
        ],
    }))
    .expect("attestation");
    (attestation_config, [provenance, sbom], attestation)
}

/// The archive's blobs and the digests a test looks for.
pub(crate) struct PartialIndex {
    /// Blobs in the archive, in the order Docker writes them.
    blobs: Vec<(String, Vec<u8>)>,
    index_json: Vec<u8>,
    manifest_json: Vec<u8>,
    /// The image index: the image ID.
    pub(crate) index: String,
    /// The present arm64 image: manifest, config, layer and the layer's diff ID.
    pub(crate) image: String,
    pub(crate) config: String,
    pub(crate) layer: String,
    pub(crate) diff_id: String,
    /// The present attestation of the arm64 image: manifest, config, statements.
    pub(crate) attestation: String,
    pub(crate) attestation_config: String,
    pub(crate) statements: Vec<String>,
    /// Named by the index, not in the archive.
    pub(crate) missing_image: String,
    pub(crate) missing_attestation: String,
}

impl PartialIndex {
    #[must_use]
    pub(crate) fn new() -> Self {
        let (layer, diff_id, config, manifest) = image_blobs();
        let (attestation_config, [provenance, sbom], attestation) = attestation_blobs();

        // Stand-ins for the absent amd64 manifest and its attestation: only their digests and
        // sizes are in the index.
        let missing_image = br#"{"absent":"linux/amd64 image manifest"}"#;
        let missing_attestation = br#"{"absent":"attestation of the linux/amd64 image"}"#;
        let entry = |bytes: &[u8], platform: Value, annotations: Option<Value>| {
            let mut d = descriptor(MANIFEST, bytes);
            if let Some(annotations) = annotations {
                d["annotations"] = annotations;
            }
            d["platform"] = platform;
            d
        };
        let attests = |subject: &[u8]| {
            Some(json!({
                "vnd.docker.reference.digest": digest(subject),
                "vnd.docker.reference.type": "attestation-manifest",
            }))
        };
        let unknown = json!({"architecture": "unknown", "os": "unknown"});
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX,
            "manifests": [
                entry(missing_image, json!({"architecture": "amd64", "os": "linux"}), None),
                entry(&manifest, json!({"architecture": "arm64", "os": "linux", "variant": "v8"}), None),
                entry(missing_attestation, unknown.clone(), attests(missing_image)),
                entry(&attestation, unknown, attests(&manifest)),
            ],
        }))
        .expect("index");

        let mut top = descriptor(INDEX, &index);
        top["annotations"] = json!({
            "io.containerd.image.name": NAME,
            "org.opencontainers.image.ref.name": NAME.rsplit_once(':').map_or("latest", |(_, tag)| tag),
        });
        let index_json = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX,
            "manifests": [top],
        }))
        .expect("index.json");
        let blob_path = |bytes: &[u8]| format!("blobs/sha256/{}", &digest(bytes)[7..]);
        let manifest_json = serde_json::to_vec(&json!([{
            "Config": blob_path(&config),
            "RepoTags": [NAME],
            "Layers": [blob_path(&layer)],
        }]))
        .expect("manifest.json");

        let result = Self {
            index: digest(&index),
            image: digest(&manifest),
            config: digest(&config),
            layer: digest(&layer),
            diff_id: diff_id.clone(),
            attestation: digest(&attestation),
            attestation_config: digest(&attestation_config),
            statements: vec![digest(&provenance), digest(&sbom)],
            missing_image: digest(missing_image),
            missing_attestation: digest(missing_attestation),
            blobs: Vec::new(),
            index_json,
            manifest_json,
        };
        Self {
            blobs: [
                index,
                manifest,
                config,
                layer,
                attestation,
                attestation_config,
                provenance,
                sbom,
            ]
            .into_iter()
            .map(|bytes| (digest(&bytes), bytes))
            .collect(),
            ..result
        }
    }

    /// The archive as Docker saved it.
    #[must_use]
    pub(crate) fn tar(&self) -> Vec<u8> {
        self.build(|_, bytes| Some(bytes.to_vec()))
    }

    /// The archive without the blob `digest`: a broken save.
    #[must_use]
    pub(crate) fn without(&self, digest: &str) -> Vec<u8> {
        self.build(|d, bytes| (d != digest).then(|| bytes.to_vec()))
    }

    /// The archive with other bytes under the name of blob `digest`: damaged data.
    #[must_use]
    pub(crate) fn corrupted(&self, digest: &str) -> Vec<u8> {
        self.build(|d, bytes| {
            let mut bytes = bytes.to_vec();
            if d == digest {
                bytes[0] ^= 0xff;
            }
            Some(bytes)
        })
    }

    fn build(&self, blob: impl Fn(&str, &[u8]) -> Option<Vec<u8>>) -> Vec<u8> {
        let mut tar = archive::directories().expect("directories");
        for (digest, bytes) in &self.blobs {
            if let Some(bytes) = blob(digest, bytes) {
                let name = archive::blob_path(digest).expect("blob path");
                tar.extend(archive::file(&name, &bytes).expect("blob"));
            }
        }
        tar.extend(archive::file("index.json", &self.index_json).expect("index.json"));
        tar.extend(archive::file("manifest.json", &self.manifest_json).expect("manifest.json"));
        tar.extend(archive::file("oci-layout", archive::oci_layout()).expect("oci-layout"));
        tar.extend_from_slice(&archive::trailer());
        tar
    }
}

/// Loads `tar` and returns the printed lines, or the error.
async fn load(images: &ContainerdImages, tar: Vec<u8>) -> Result<Vec<String>, ImageError> {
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
    let mut messages = images.load(receiver);
    let mut lines = Vec::new();
    while let Some(message) = messages.recv().await {
        lines.push(message?.stream);
    }
    Ok(lines)
}

/// Runs a garbage collection: deleting a lease synchronously collects everything unreferenced.
async fn collect_garbage(containerd: &Containerd) {
    let lease = containerd
        .leases()
        .create(CreateLease::default())
        .await
        .expect("create lease")
        .into_inner()
        .lease
        .expect("lease")
        .id;
    containerd
        .leases()
        .delete(DeleteLease {
            id: lease,
            sync: true,
        })
        .await
        .expect("delete lease with garbage collection");
}

/// The labels of blob `digest`, or `None` if the store does not have it.
async fn labels(containerd: &Containerd, digest: &str) -> Option<HashMap<String, String>> {
    match containerd
        .content()
        .info(InfoRequest {
            digest: digest.to_owned(),
        })
        .await
    {
        Ok(info) => Some(info.into_inner().info.expect("info").labels),
        Err(status) if status.code() == Code::NotFound => None,
        Err(status) => panic!("content info {digest}: {status}"),
    }
}

/// `docker image inspect --manifests`, as JSON.
async fn inspect(images: &ContainerdImages) -> Result<Value, ImageError> {
    let options = InspectOptions {
        manifests: true,
        platform: None,
    };
    let inspect = images.inspect(NAME, options).await?;
    Ok(serde_json::to_value(inspect).expect("inspect JSON"))
}

/// The loaded image as Moby keeps a partially saved index: the index as its ID, the present
/// image and attestation available, the absent ones listed as unavailable.
fn assert_partial_image(fixture: &PartialIndex, inspect: &Value) {
    assert_eq!(inspect["Id"], fixture.index.as_str(), "{inspect}");
    assert_eq!(
        inspect["RootFS"]["Layers"],
        json!([fixture.diff_id]),
        "{inspect}"
    );
    let manifests: Vec<(String, bool, String)> = inspect["Manifests"]
        .as_array()
        .expect("manifests")
        .iter()
        .map(|m| {
            (
                m["ID"].as_str().expect("ID").to_owned(),
                m["Available"].as_bool().expect("Available"),
                m["Kind"].as_str().expect("Kind").to_owned(),
            )
        })
        .collect();
    let expected = [
        (&fixture.missing_image, false, "image"),
        (&fixture.image, true, "image"),
        (&fixture.missing_attestation, false, "attestation"),
        (&fixture.attestation, true, "attestation"),
    ]
    .map(|(d, available, kind)| (d.clone(), available, kind.to_owned()));
    assert_eq!(manifests, expected, "{inspect}");
    let attestation = &inspect["Manifests"][3];
    assert_eq!(
        attestation["AttestationData"]["For"],
        fixture.image.as_str(),
        "{inspect}"
    );
}

/// The present content outlives the load's lease: the garbage collector reaches every blob
/// of the present image and attestation from the image record.
async fn assert_kept(containerd: &Containerd, fixture: &PartialIndex, unpacks: bool) {
    collect_garbage(containerd).await;
    for digest in [
        &fixture.index,
        &fixture.image,
        &fixture.config,
        &fixture.layer,
    ] {
        assert!(
            labels(containerd, digest).await.is_some(),
            "{digest} collected"
        );
    }
    let attestation = labels(containerd, &fixture.attestation)
        .await
        .expect("attestation manifest collected");
    assert_eq!(
        attestation.get("containerd.io/gc.ref.content.config"),
        Some(&fixture.attestation_config),
        "{attestation:?}"
    );
    for (index, statement) in fixture.statements.iter().enumerate() {
        assert_eq!(
            attestation.get(&format!("containerd.io/gc.ref.content.{index}")),
            Some(statement),
            "{attestation:?}"
        );
    }
    for digest in std::iter::once(&fixture.attestation_config).chain(&fixture.statements) {
        assert!(
            labels(containerd, digest).await.is_some(),
            "{digest} collected"
        );
    }
    for digest in [&fixture.missing_image, &fixture.missing_attestation] {
        assert!(
            labels(containerd, digest).await.is_none(),
            "{digest} appeared"
        );
    }
    if unpacks {
        let config = labels(containerd, &fixture.config).await.expect("config");
        assert!(
            config.contains_key("containerd.io/gc.ref.snapshot.overlayfs"),
            "the guest's image is unpacked: {config:?}"
        );
    }
}

/// The names in a tar.
fn tar_names(tar: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut offset = 0;
    while offset + archive::BLOCK <= tar.len() && tar[offset] != 0 {
        let header = &tar[offset..offset + archive::BLOCK];
        let name = header[..100].split(|b| *b == 0).next().expect("name");
        names.push(String::from_utf8_lossy(name).into_owned());
        let size = std::str::from_utf8(&header[124..136])
            .expect("size")
            .trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size, 8).expect("octal size");
        offset += archive::BLOCK + size + archive::padding(size as u64);
    }
    names
}

/// `docker load` of the partial index in a fresh namespace of `containerd` (`prefix-…`), then
/// save, remove and load it again; broken variants of the archive fail and leave no image.
/// `unpacks`: containerd can unpack the guest's platform (the Hafen VM, not an amd64 host).
pub(crate) async fn check(containerd: &Containerd, prefix: &str, unpacks: bool) {
    let fixture = PartialIndex::new();
    let namespace = |case: &str| {
        let containerd = containerd
            .with_namespace(&format!("{prefix}-{case}"))
            .expect("namespace");
        (
            ContainerdImages::new(containerd.clone(), Vec::new()),
            containerd,
        )
    };

    let (images, store) = namespace("valid");
    let lines = load(&images, fixture.tar())
        .await
        .expect("partial index loads");
    assert_eq!(lines, [format!("Loaded image: {NAME}\n")]);
    assert_partial_image(&fixture, &inspect(&images).await.expect("inspect"));
    assert_kept(&store, &fixture, unpacks).await;

    // docker save → rmi → load keeps the image and its present attestation.
    let request = SaveRequest {
        names: vec![NAME.to_owned()],
        platform: None,
    };
    let mut stream = images.save(request).await.expect("save");
    let mut saved = Vec::new();
    while let Some(chunk) = stream.recv().await {
        saved.extend_from_slice(&chunk.expect("save chunk"));
    }
    let names = tar_names(&saved);
    for digest in std::iter::once(&fixture.attestation).chain(&fixture.statements) {
        let path = archive::blob_path(digest).expect("path");
        assert!(names.contains(&path), "{path} not saved: {names:?}");
    }
    images.remove(NAME, false).await.expect("rmi");
    assert!(matches!(
        inspect(&images).await,
        Err(ImageError::NotFound(_))
    ));
    let lines = load(&images, saved).await.expect("saved archive loads");
    assert_eq!(lines, [format!("Loaded image: {NAME}\n")]);
    assert_partial_image(&fixture, &inspect(&images).await.expect("inspect"));
    assert_kept(&store, &fixture, unpacks).await;

    // containerd stores a blob under the digest of its bytes, whatever its name: a damaged
    // attestation is an absent one, which Moby's `WithSkipMissing` loads without as well.
    let (images, _) = namespace("corrupt-attestation");
    let lines = load(&images, fixture.corrupted(&fixture.attestation))
        .await
        .expect("an image without its attestation loads");
    assert_eq!(lines, [format!("Loaded image: {NAME}\n")]);
    let image = inspect(&images).await.expect("inspect");
    assert_eq!(image["Manifests"][1]["Available"], true, "{image}");
    assert_eq!(image["Manifests"][3]["Available"], false, "{image}");

    let mut garbage = b"not an image archive".to_vec();
    garbage.resize(4 * archive::BLOCK, b'x');
    let broken = [
        ("no-layer", fixture.without(&fixture.layer)),
        ("no-config", fixture.without(&fixture.config)),
        ("no-index", fixture.without(&fixture.index)),
        ("no-statement", fixture.without(&fixture.statements[1])),
        (
            "no-attestation-config",
            fixture.without(&fixture.attestation_config),
        ),
        ("corrupt-layer", fixture.corrupted(&fixture.layer)),
        ("corrupt-image", fixture.corrupted(&fixture.image)),
        ("garbage", garbage),
    ];
    for (case, tar) in broken {
        let (images, _) = namespace(case);
        let error = load(&images, tar).await.expect_err(case);
        eprintln!("{case}: {error}");
        assert!(
            matches!(inspect(&images).await, Err(ImageError::NotFound(_))),
            "{case}: no image is left"
        );
    }
}
