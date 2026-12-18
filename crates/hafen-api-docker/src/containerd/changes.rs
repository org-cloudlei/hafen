//! `docker diff` (`GET /containers/{id}/changes`) on containerd. Moby's containerd image store
//! walks the container's root file system and a view of the image's (`archive.ChangesDirs`).
//! Here containerd's differ in the guest does the walking:
//!
//! 1. A forward diff (image → container) lists every changed path, with whiteouts for the
//!    deleted ones and the parent directories of each change.
//! 2. A reverse diff (container → image) has a whiteout for every path the container added.
//!
//! A path of the forward diff is added if the reverse diff deletes it or one of its parents,
//! deleted if it is a whiteout and modified otherwise. Below an opaque directory, what the
//! reverse diff restores and the forward diff does not keep was deleted. Both diffs are
//! written uncompressed under a lease of their own and only their tar headers are read; the
//! content goes with the lease.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use hafen_containerd::services::content::v1::ReadContentRequest;
use hafen_containerd::services::diff::v1::DiffRequest;
use hafen_containerd::services::leases::v1::{
    CreateRequest as CreateLease, DeleteRequest as DeleteLease,
};
use hafen_containerd::services::snapshots::v1::{
    Kind, MountsRequest, RemoveSnapshotRequest, StatSnapshotRequest, ViewSnapshotRequest,
};
use hafen_containerd::types::Mount;
use hafen_containerd::{Containerd, stream_id};
use tonic::Status;

use super::image::SNAPSHOTTER;
use super::leased;
use crate::containers::runtime::{Change, ChangeKind};

/// An uncompressed layer: the tar headers can be read as they arrive.
const TAR_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar";
const BLOCK: usize = 512;
/// Prefix of a whiteout file (deleted path) in a layer.
const WHITEOUT: &str = ".wh.";
/// Name of the marker of an opaque directory (its lower contents are hidden).
const OPAQUE: &str = ".wh..wh..opq";
/// Largest PAX or GNU long-name record read.
const MAX_RECORD: usize = 1 << 20;

/// The changes of container `id`'s root file system against its image.
pub(super) async fn changes(
    containerd: &Containerd,
    id: &str,
    started: bool,
) -> Result<Vec<Change>, Status> {
    let lease = containerd
        .leases()
        .create(CreateLease::default())
        .await?
        .into_inner()
        .lease
        .map_or_else(String::new, |lease| lease.id);
    let mut views = Vec::new();
    let result = diffs(containerd, &lease, id, &mut views).await;
    for view in views {
        let removed = containerd
            .snapshots()
            .remove(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: view.clone(),
            })
            .await;
        if let Err(status) = removed {
            tracing::debug!(view, %status, "cannot remove the diff's view");
        }
    }
    if let Err(status) = containerd
        .leases()
        .delete(DeleteLease {
            id: lease.clone(),
            sync: false,
        })
        .await
    {
        tracing::warn!(lease, %status, "could not delete the diff's lease");
    }
    let (forward, reverse) = result?;
    Ok(classify(&forward, &reverse, started))
}

async fn diffs(
    containerd: &Containerd,
    lease: &str,
    id: &str,
    views: &mut Vec<String>,
) -> Result<(Vec<Entry>, Vec<Entry>), Status> {
    let snapshot = containerd
        .snapshots()
        .stat(StatSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: id.to_owned(),
        })
        .await?
        .into_inner()
        .info
        .ok_or_else(|| Status::not_found(format!("containerd has no snapshot {id}")))?;
    let upper = if snapshot.kind == Kind::Active as i32 {
        containerd
            .snapshots()
            .mounts(MountsRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: id.to_owned(),
            })
            .await?
            .into_inner()
            .mounts
    } else {
        view(containerd, lease, id, views).await?
    };
    let lower = view(containerd, lease, &snapshot.parent, views).await?;
    let forward = diff(containerd, lease, lower.clone(), upper.clone()).await?;
    let reverse = diff(containerd, lease, upper, lower).await?;
    Ok((
        entries(containerd, &forward).await?,
        entries(containerd, &reverse).await?,
    ))
}

/// A read-only view of `parent` (empty: of nothing); its key goes into `views`.
async fn view(
    containerd: &Containerd,
    lease: &str,
    parent: &str,
    views: &mut Vec<String>,
) -> Result<Vec<Mount>, Status> {
    let key = stream_id("hafen-changes-view");
    let mounts = containerd
        .snapshots()
        .view(leased(
            lease,
            ViewSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: key.clone(),
                parent: parent.to_owned(),
                labels: HashMap::new(),
            },
        ))
        .await?
        .into_inner()
        .mounts;
    views.push(key);
    Ok(mounts)
}

/// Writes what turns `left` into `right` as an uncompressed layer; its digest.
async fn diff(
    containerd: &Containerd,
    lease: &str,
    left: Vec<Mount>,
    right: Vec<Mount>,
) -> Result<String, Status> {
    containerd
        .diff()
        .diff(leased(
            lease,
            DiffRequest {
                left,
                right,
                media_type: TAR_MEDIA_TYPE.to_owned(),
                r#ref: String::new(),
                labels: HashMap::new(),
                source_date_epoch: None,
            },
        ))
        .await?
        .into_inner()
        .diff
        .map(|written| written.digest)
        .ok_or_else(|| Status::internal("containerd's differ wrote no layer"))
}

/// The entries of the layer `digest`, read as it streams.
async fn entries(containerd: &Containerd, digest: &str) -> Result<Vec<Entry>, Status> {
    let mut stream = containerd
        .content()
        .read(ReadContentRequest {
            digest: digest.to_owned(),
            offset: 0,
            size: 0,
        })
        .await?
        .into_inner();
    let mut reader = TarHeaders::default();
    while let Some(chunk) = stream.message().await? {
        reader
            .feed(&chunk.data)
            .map_err(|error| Status::data_loss(format!("layer {digest}: {error}")))?;
    }
    Ok(reader.entries)
}

/// One entry of a layer: its path (relative, without `./` or a trailing `/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) path: String,
    node: Node,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    /// Mode, UID and GID from the same differ on both sides. Mount creation changes the
    /// directory's mtime, but a chmod or chown must still show up in the result.
    Directory([u8; 24]),
    EmptyFile,
    Other,
}

/// Reads the names of a tar stream's entries and skips their contents: ustar names with their
/// prefix, PAX `path` records and GNU long names.
#[derive(Debug, Default)]
pub(crate) struct TarHeaders {
    entries: Vec<Entry>,
    header: Vec<u8>,
    /// Content bytes still to skip.
    skip: u64,
    /// The record being read (PAX or GNU long name) and how many bytes of it are left.
    record: Option<(u8, Vec<u8>, usize)>,
    /// The name the next header takes from a PAX or GNU record.
    long_name: Option<String>,
    ended: bool,
}

impl TarHeaders {
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        while !bytes.is_empty() && !self.ended {
            if let Some((_, record, left)) = &mut self.record
                && *left > 0
            {
                let length = bytes.len().min(*left);
                record.extend_from_slice(&bytes[..length]);
                *left -= length;
                bytes = &bytes[length..];
                if *left == 0 {
                    self.finish_record();
                }
                continue;
            }
            if self.skip > 0 {
                let length = bytes
                    .len()
                    .min(usize::try_from(self.skip).unwrap_or(usize::MAX));
                self.skip -= length as u64;
                bytes = &bytes[length..];
                continue;
            }
            let length = bytes.len().min(BLOCK - self.header.len());
            self.header.extend_from_slice(&bytes[..length]);
            bytes = &bytes[length..];
            if self.header.len() == BLOCK {
                let header = std::mem::take(&mut self.header);
                self.header_block(&header)?;
            }
        }
        Ok(())
    }

    fn header_block(&mut self, header: &[u8]) -> Result<(), String> {
        if header.iter().all(|&b| b == 0) {
            self.ended = true;
            return Ok(());
        }
        let size = size(&header[124..136]).ok_or("invalid size in a tar header")?;
        let padded = size
            .checked_next_multiple_of(BLOCK as u64)
            .ok_or("tar entry size including padding overflows")?;
        let kind = header[156];
        match kind {
            b'x' | b'L' => {
                let length = usize::try_from(size)
                    .ok()
                    .filter(|&length| length <= MAX_RECORD)
                    .ok_or("tar record too large")?;
                self.skip = padded - size;
                if length == 0 {
                    return Ok(());
                }
                self.record = Some((kind, Vec::with_capacity(length), length));
            }
            b'g' => self.skip = padded,
            _ => {
                let name = self.long_name.take().unwrap_or_else(|| ustar_name(header));
                self.skip = padded;
                // Hard and symbolic links, devices and FIFOs have no content.
                if matches!(kind, b'1' | b'2' | b'3' | b'4' | b'6') {
                    self.skip = 0;
                }
                let path = clean(&name);
                if !path.is_empty() {
                    let node = match kind {
                        b'5' => {
                            let mut attributes = [0; 24];
                            attributes.copy_from_slice(&header[100..124]);
                            Node::Directory(attributes)
                        }
                        0 | b'0' if size == 0 => Node::EmptyFile,
                        _ => Node::Other,
                    };
                    self.entries.push(Entry { path, node });
                }
            }
        }
        Ok(())
    }

    fn finish_record(&mut self) {
        let Some((kind, record, _)) = self.record.take() else {
            return;
        };
        if kind == b'L' {
            let name = record.split(|&b| b == 0).next().unwrap_or_default();
            self.long_name = Some(String::from_utf8_lossy(name).into_owned());
            return;
        }
        // PAX: `<length> <key>=<value>\n` records.
        let mut rest = record.as_slice();
        while let Some(space) = rest.iter().position(|&b| b == b' ') {
            let Some(length) = std::str::from_utf8(&rest[..space])
                .ok()
                .and_then(|l| l.parse::<usize>().ok())
                .filter(|&l| l > space && l <= rest.len())
            else {
                break;
            };
            let field = &rest[space + 1..length];
            let field = field.strip_suffix(b"\n").unwrap_or(field);
            if let Some(path) = field.strip_prefix(b"path=") {
                self.long_name = Some(String::from_utf8_lossy(path).into_owned());
            }
            rest = &rest[length..];
        }
    }
}

/// A ustar name: `prefix/name`.
fn ustar_name(header: &[u8]) -> String {
    let field = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes.split(|&b| b == 0).next().unwrap_or_default()).into_owned()
    };
    let name = field(&header[..100]);
    if &header[257..262] == b"ustar" {
        let prefix = field(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

/// An octal size, or a base-256 one (first byte with the high bit set).
fn size(field: &[u8]) -> Option<u64> {
    if field[0] & 0x80 != 0 {
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value.checked_mul(256)?.checked_add(u64::from(byte))?;
        }
        return Some(value);
    }
    let text = std::str::from_utf8(field).ok()?.trim_matches(['\0', ' ']);
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

/// `./a/b/` → `a/b`; the root is empty.
fn clean(name: &str) -> String {
    let name = name.trim_start_matches("./").trim_start_matches('/');
    let name = name.trim_end_matches('/');
    if name == "." {
        String::new()
    } else {
        name.to_owned()
    }
}

/// `dir/.wh.name` → `dir/name`; `None` for any other path and for the opaque marker.
fn whiteout_target(path: &str) -> Option<String> {
    let (dir, base) = path.rsplit_once('/').map_or(("", path), |(d, b)| (d, b));
    if base == OPAQUE {
        return None;
    }
    let target = base.strip_prefix(WHITEOUT)?;
    Some(if dir.is_empty() {
        target.to_owned()
    } else {
        format!("{dir}/{target}")
    })
}

/// The directory an opaque marker makes opaque.
fn opaque_dir(path: &str) -> Option<&str> {
    match path.rsplit_once('/') {
        Some((dir, OPAQUE)) => Some(dir),
        None if path == OPAQUE => Some(""),
        _ => None,
    }
}

/// `path` or one of its parent directories is in `set`.
fn under(path: &str, set: &BTreeSet<String>) -> bool {
    let mut current = path;
    loop {
        if set.contains(current) {
            return true;
        }
        match current.rsplit_once('/') {
            Some((parent, _)) => current = parent,
            None => return false,
        }
    }
}

/// The changes, by path, from the forward (image → container) and the reverse diff.
fn classify(forward: &[Entry], reverse: &[Entry], started: bool) -> Vec<Change> {
    let added: BTreeSet<String> = reverse
        .iter()
        .filter_map(|entry| whiteout_target(&entry.path))
        .collect();
    let mut changes: BTreeMap<String, ChangeKind> = BTreeMap::new();
    let mut opaque = Vec::new();
    for entry in forward {
        if let Some(dir) = opaque_dir(&entry.path) {
            opaque.push(dir.to_owned());
        } else if let Some(target) = whiteout_target(&entry.path) {
            changes.insert(target, ChangeKind::Delete);
        } else {
            let kind = if under(&entry.path, &added) {
                ChangeKind::Add
            } else {
                ChangeKind::Modify
            };
            changes.insert(entry.path.clone(), kind);
        }
    }
    // An opaque directory hides what was below it: what the reverse diff brings back directly
    // under it and the container does not have again was deleted.
    for dir in opaque {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        for entry in reverse {
            let Some(rest) = entry.path.strip_prefix(&prefix) else {
                continue;
            };
            if rest.is_empty() || rest.contains('/') || whiteout_target(&entry.path).is_some() {
                continue;
            }
            changes
                .entry(entry.path.clone())
                .or_insert(ChangeKind::Delete);
        }
    }
    if started {
        remove_mount_points(&mut changes, forward, reverse);
    }
    changes
        .into_iter()
        .map(|(path, kind)| Change {
            path: format!("/{path}"),
            kind,
        })
        .collect()
}

/// Moby compares against an init layer with the standard mount points already present.
/// Youki creates the missing ones in the writable layer. Ignore only the newly added
/// placeholders, preserving deletions, edits and any other changes under their parents.
fn remove_mount_points(
    changes: &mut BTreeMap<String, ChangeKind>,
    forward: &[Entry],
    reverse: &[Entry],
) {
    let mut created_network_files = false;
    for entry in forward {
        let path = entry.path.as_str();
        if changes.get(path) != Some(&ChangeKind::Add) {
            continue;
        }
        match (path, &entry.node) {
            ("etc/hostname" | "etc/hosts" | "etc/resolv.conf", Node::EmptyFile) => {
                changes.remove(path);
                created_network_files = true;
            }
            ("proc" | "sys" | "dev", Node::Directory(_)) => {
                let prefix = format!("{path}/");
                if !changes.keys().any(|key| key.starts_with(&prefix)) {
                    changes.remove(path);
                }
            }
            _ => {}
        }
    }
    if created_network_files
        && !changes.keys().any(|key| key.starts_with("etc/"))
        && let Some(etc) = forward.iter().find(|entry| entry.path == "etc")
        && matches!(etc.node, Node::Directory(_))
        && (changes.get("etc") == Some(&ChangeKind::Add)
            || reverse.iter().any(|entry| entry == etc))
    {
        changes.remove("etc");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, kind: u8, size: u64) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        let size = format!("{size:011o}\0");
        block[124..136].copy_from_slice(size.as_bytes());
        block[156] = kind;
        block[257..263].copy_from_slice(b"ustar\0");
        block
    }

    #[test]
    fn oversized_binary_entry_is_rejected_before_padding() {
        let mut block = header("entry", b'0', 0);
        block[124..128].copy_from_slice(&[0x80, 0, 0, 0]);
        block[128..136].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(TarHeaders::default().feed(&block).is_err());
    }

    fn file(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut out = header(name, b'0', contents.len() as u64);
        out.extend_from_slice(contents);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
        out
    }

    fn pax_path(path: &str) -> Vec<u8> {
        let body = |length: usize| format!("{length} path={path}\n");
        let mut length = body(0).len();
        while body(length).len() != length {
            length = body(length).len();
        }
        file("PaxHeaders/x", body(length).as_bytes())
            .into_iter()
            .enumerate()
            .map(|(i, b)| if i == 156 { b'x' } else { b })
            .collect()
    }

    fn read(tar: &[u8], chunk: usize) -> Vec<String> {
        let mut reader = TarHeaders::default();
        for part in tar.chunks(chunk) {
            reader.feed(part).unwrap();
        }
        reader.entries.into_iter().map(|e| e.path).collect()
    }

    fn entries(paths: &[&str]) -> Vec<Entry> {
        paths
            .iter()
            .map(|p| Entry {
                path: (*p).to_owned(),
                node: Node::Other,
            })
            .collect()
    }

    fn kinds(changes: &[Change]) -> Vec<(&str, ChangeKind)> {
        changes.iter().map(|c| (c.path.as_str(), c.kind)).collect()
    }

    #[test]
    fn names_come_from_headers_pax_and_long_names() {
        let long = format!("dir/{}", "n".repeat(150));
        let mut tar = header("./", b'5', 0);
        tar.extend(header("etc/", b'5', 0));
        tar.extend(file("etc/passwd", &[b'x'; 700]));
        tar.extend(pax_path(&long));
        tar.extend(file("ignored-short-name", b"data"));
        tar.extend(
            file("././@LongLink", format!("{long}2\0").as_bytes())
                .into_iter()
                .enumerate()
                .map(|(i, b)| if i == 156 { b'L' } else { b }),
        );
        tar.extend(file("ignored-too", b""));
        tar.extend(header("etc/.wh.shadow", b'0', 0));
        tar.extend(header("link", b'2', 0));
        tar.extend(vec![0u8; 2 * BLOCK]);
        tar.extend(b"garbage after the end");
        for chunk in [1, 7, 512, 4096] {
            assert_eq!(
                read(&tar, chunk),
                [
                    "etc".to_owned(),
                    "etc/passwd".to_owned(),
                    long.clone(),
                    format!("{long}2"),
                    "etc/.wh.shadow".to_owned(),
                    "link".to_owned()
                ],
                "chunks of {chunk}"
            );
        }
    }

    #[test]
    fn base_256_sizes() {
        assert_eq!(size(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]), Some(256));
        assert_eq!(size(b"00000001000\0"), Some(512));
        assert_eq!(size(b"\0\0\0\0\0\0\0\0\0\0\0\0"), Some(0));
        assert_eq!(size(b"zz\0\0\0\0\0\0\0\0\0\0"), None);
    }

    /// Moby's `TestDiff`: `mkdir /foo; echo xyzzy > /foo/bar`.
    #[test]
    fn a_new_directory_and_its_contents_are_added() {
        let changes = classify(&entries(&["foo", "foo/bar"]), &entries(&[".wh.foo"]), true);
        assert_eq!(
            kinds(&changes),
            [("/foo", ChangeKind::Add), ("/foo/bar", ChangeKind::Add)]
        );
    }

    #[test]
    fn only_empty_runtime_mount_points_disappear_after_start() {
        let mut forward = TarHeaders::default();
        let mut reverse = TarHeaders::default();
        for dir in ["etc", "proc", "sys"] {
            forward.feed(&header(dir, b'5', 0)).unwrap();
        }
        reverse.feed(&header("etc", b'5', 0)).unwrap();
        for name in ["hostname", "hosts", "resolv.conf"] {
            forward.feed(&file(&format!("etc/{name}"), b"")).unwrap();
            reverse
                .feed(&file(&format!("etc/.wh.{name}"), b""))
                .unwrap();
        }
        for dir in ["proc", "sys"] {
            reverse.feed(&file(&format!(".wh.{dir}"), b"")).unwrap();
        }
        let before = classify(&forward.entries, &reverse.entries, false);
        assert_eq!(before.len(), 6);
        assert_eq!(
            classify(&forward.entries, &reverse.entries, true),
            Vec::<Change>::new()
        );

        // A metadata change or a sibling of a mount point still matters.
        reverse.entries[0].node = Node::Directory([1; 24]);
        assert_eq!(
            kinds(&classify(&forward.entries, &reverse.entries, true)),
            [("/etc", ChangeKind::Modify)]
        );
        reverse.entries[0].node = Node::Directory([0; 24]);
        forward.feed(&file("etc/custom", b"mine")).unwrap();
        reverse.feed(&file("etc/.wh.custom", b"")).unwrap();
        assert_eq!(
            kinds(&classify(&forward.entries, &reverse.entries, true)),
            [
                ("/etc", ChangeKind::Modify),
                ("/etc/custom", ChangeKind::Add)
            ]
        );
    }

    #[test]
    fn real_files_and_whiteouts_at_mount_paths_still_count() {
        let mut forward = TarHeaders::default();
        forward.feed(&file("etc/hosts", b"mine")).unwrap();
        forward.feed(&file("etc/.wh.hostname", b"")).unwrap();
        forward.feed(&file("etc/resolv.conf", b"")).unwrap();
        forward.feed(&file("sys", b"")).unwrap();
        let reverse = entries(&["etc/.wh.hosts", "etc/resolv.conf", ".wh.sys"]);
        assert_eq!(
            kinds(&classify(&forward.entries, &reverse, true)),
            [
                ("/etc/hostname", ChangeKind::Delete),
                ("/etc/hosts", ChangeKind::Add),
                ("/etc/resolv.conf", ChangeKind::Modify),
                ("/sys", ChangeKind::Add),
            ]
        );
    }

    #[test]
    fn modified_deleted_and_added_files_with_their_parents() {
        let forward = entries(&[
            "etc",
            "etc/passwd",
            "etc/new",
            "etc/.wh.shadow",
            "tmp",
            "tmp/.wh.cache",
        ]);
        let reverse = entries(&[
            "etc",
            "etc/passwd",
            "etc/shadow",
            "etc/.wh.new",
            "tmp",
            "tmp/cache",
        ]);
        assert_eq!(
            kinds(&classify(&forward, &reverse, true)),
            [
                ("/etc", ChangeKind::Modify),
                ("/etc/new", ChangeKind::Add),
                ("/etc/passwd", ChangeKind::Modify),
                ("/etc/shadow", ChangeKind::Delete),
                ("/tmp", ChangeKind::Modify),
                ("/tmp/cache", ChangeKind::Delete),
            ]
        );
    }

    #[test]
    fn an_opaque_directory_deletes_what_it_hides() {
        // `rm -rf /data; mkdir /data; touch /data/kept`, where /data had `kept` and `old`.
        let forward = entries(&["data", "data/.wh..wh..opq", "data/kept"]);
        let reverse = entries(&["data", "data/kept", "data/old", "data/old/deep"]);
        assert_eq!(
            kinds(&classify(&forward, &reverse, true)),
            [
                ("/data", ChangeKind::Modify),
                ("/data/kept", ChangeKind::Modify),
                ("/data/old", ChangeKind::Delete),
            ]
        );
    }

    #[test]
    fn nothing_changed() {
        assert_eq!(classify(&[], &[], true), Vec::<Change>::new());
    }
}
