//! Entry points for the fuzz targets in `fuzz/` (cargo-fuzz). Compiled only with
//! `--cfg fuzzing`, which `cargo fuzz` sets; not part of the API.
//!
//! They reach parsers that are private to this crate because their input comes from outside
//! (registry documents and container file system changes).

/// Streamed layer headers from a containerd diff. A split can fall inside any header or record.
pub fn diff_headers(data: &[u8]) {
    let mut parser = crate::containerd::TarHeaders::default();
    for part in data.chunks(509) {
        if parser.feed(part).is_err() {
            break;
        }
    }
}

/// Manifest and index parsing, platform selection and the image config, as image resolution
/// does them on blobs from a registry. `media_type` is the descriptor's media type.
pub fn image_manifest(media_type: &str, blob: &[u8]) {
    crate::containerd::image::fuzz(media_type, blob);
}

/// The OCI documents the image endpoints read: manifest sizes, the image configuration and its
/// `created` time; and the references `docker load` gives a skipped attestation's content.
pub fn oci_documents(data: &[u8]) {
    crate::containerd::images::fuzz_oci(data);
    crate::containerd::images::fuzz_partial(data);
}
