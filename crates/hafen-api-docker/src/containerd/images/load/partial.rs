//! Docker saves an image index intact, even if only one platform is present locally.
//! Moby loads such archives with `WithSkipMissing`. containerd's transfer service has no
//! equivalent option. It ingests the blobs first, then walks the index. If that walk fails
//! on an absent manifest, the same lease lets us replay only the OCI metadata with an
//! explicit list of the complete platforms. No image layer is buffered or uploaded twice.

use hafen_containerd::Containerd;
use hafen_containerd::types::{Descriptor, Platform};
use tokio::sync::oneshot;

use super::super::{manifests, platform_proto, save};
use crate::images::archive::{self, BLOCK};

/// Limit the extra memory per upload. Other formats still go to containerd unchanged.
const MAX_INDEX: usize = 1024 * 1024;

/// Observe plain Docker/OCI tar streams only. Nothing here extracts files. An unfamiliar header,
/// a duplicate index or an oversized index disables the retry and leaves validation to containerd.
#[derive(Default)]
pub(super) struct Capture {
    sender: Option<oneshot::Sender<Vec<u8>>>,
    header: Vec<u8>,
    skip: usize,
    remaining: usize,
    index: Vec<u8>,
    layout: bool,
}

impl Capture {
    pub(super) fn new(sender: Option<oneshot::Sender<Vec<u8>>>) -> Self {
        Self {
            sender,
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, mut bytes: &[u8]) {
        while self.sender.is_some() && !bytes.is_empty() {
            if self.remaining > 0 {
                let length = bytes.len().min(self.remaining);
                self.index.extend_from_slice(&bytes[..length]);
                self.remaining -= length;
                bytes = &bytes[length..];
            } else if self.skip > 0 {
                let length = bytes.len().min(self.skip);
                self.skip -= length;
                bytes = &bytes[length..];
            } else {
                let length = bytes.len().min(BLOCK - self.header.len());
                self.header.extend_from_slice(&bytes[..length]);
                bytes = &bytes[length..];
                if self.header.len() == BLOCK {
                    if self.header.iter().all(|&b| b == 0) {
                        if let Some(sender) = self.sender.take()
                            && self.layout
                            && !self.index.is_empty()
                        {
                            let _ = sender.send(std::mem::take(&mut self.index));
                        }
                    } else if self.entry().is_none() {
                        self.sender = None;
                    }
                    self.header.clear();
                }
            }
        }
    }

    fn entry(&mut self) -> Option<()> {
        let header = &self.header;
        if &header[257..262] != b"ustar" || !matches!(header[156], 0 | b'0' | b'5') {
            return None;
        }
        let size = std::str::from_utf8(&header[124..136])
            .ok()?
            .trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size, 8).ok()?;
        self.skip = size.checked_add(archive::padding(size as u64))?;
        let name = header[..100].split(|b| *b == 0).next()?;
        let name = name.strip_prefix(b"./").unwrap_or(name);
        // A prefix or further path normalization could give a second header the same
        // effective name as index.json. Do not retry such archives.
        if header[345] != 0 || name.split(|b| *b == b'/').any(|p| p == b".." || p == b".") {
            return None;
        }
        if header[156] != b'5' {
            match name {
                b"index.json" => {
                    if !self.index.is_empty() || !(1..=MAX_INDEX).contains(&size) {
                        return None;
                    }
                    self.remaining = size;
                    self.skip -= size;
                }
                b"oci-layout" => self.layout = true,
                _ => {}
            }
        }
        Some(())
    }
}

/// Each named image must have a complete manifest. A missing layer, config or top-level
/// target is an error, never a reason to mask a broken archive with a different platform.
pub(super) async fn platforms(containerd: &Containerd, index: &[u8]) -> Option<Vec<Platform>> {
    let children = save::index_children("", index)?;
    let mut platforms = Vec::new();
    let mut missing = false;
    for child in children {
        let target = Descriptor {
            media_type: child.media_type,
            digest: child.digest,
            size: child.size,
            ..Descriptor::default()
        };
        let mut complete = false;
        for manifest in manifests::walk(containerd, &target).await.ok()? {
            if !manifest.available {
                if manifest.content_size != 0 || manifest.index_platform.is_none() {
                    return None;
                }
                missing = true;
                continue;
            }
            if manifest.kind == manifests::Kind::Image {
                complete = true;
            }
            if let Some(platform) = manifest.platform() {
                let platform = platform_proto(&platform);
                if !platforms.contains(&platform) {
                    platforms.push(platform);
                }
            }
        }
        if !complete {
            return None;
        }
    }
    (missing && !platforms.is_empty()).then_some(platforms)
}

pub(super) fn metadata(index: &[u8]) -> Option<Vec<u8>> {
    let mut tar = archive::file("index.json", index).ok()?;
    tar.extend(archive::file("oci-layout", archive::oci_layout()).ok()?);
    tar.extend_from_slice(&archive::trailer());
    Some(tar)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(archive: &[u8], chunk: usize) -> Option<Vec<u8>> {
        let (sender, mut receiver) = oneshot::channel();
        let mut capture = Capture::new(Some(sender));
        for part in archive.chunks(chunk) {
            capture.observe(part);
        }
        receiver.try_recv().ok()
    }

    #[test]
    fn keeps_only_the_index_across_arbitrary_upload_boundaries() {
        let index = vec![b'X'; BLOCK + 17];
        let mut tar = archive::directories().unwrap();
        tar.extend(archive::file("blobs/sha256/ignore", &metadata(b"nested").unwrap()).unwrap());
        tar.extend(metadata(&index).unwrap());
        for chunk in [1, BLOCK - 1, BLOCK, BLOCK + 1, tar.len()] {
            assert_eq!(capture(&tar, chunk).as_deref(), Some(index.as_slice()));
        }
    }

    #[test]
    fn no_retry_for_incomplete_or_ambiguous_metadata() {
        let mut tar = archive::file("index.json", b"one").unwrap();
        assert_eq!(capture(&tar, 50), None);
        tar.extend(metadata(b"two").unwrap());
        assert_eq!(capture(&tar, BLOCK), None);
        let mut tar = metadata(b"index").unwrap();
        tar[156] = b'x';
        assert_eq!(capture(&tar, 17), None);
        assert_eq!(
            capture(&metadata(&vec![0; MAX_INDEX + 1]).unwrap(), BLOCK),
            None
        );
    }
}
