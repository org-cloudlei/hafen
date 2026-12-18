//! What a registry sends about an image, as the daemon reads it back from containerd's content
//! store: index and manifest parsing, platform selection, the image config and its runtime
//! defaults, manifest sizes and the `created` time, and the garbage collector references
//! `docker load` derives from a manifest.
//!
//! Input: `descriptor media type \n blob`. Requires `--cfg fuzzing` (set by `cargo fuzz`).

#![no_main]

use hafen_api_docker::fuzzing;
use hafen_fuzz::split;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let parts = split(data, b"\n", 2);
    let media_type = String::from_utf8_lossy(parts[0]);
    let blob = parts.get(1).copied().unwrap_or_default();
    fuzzing::image_manifest(&media_type, blob);
    fuzzing::oci_documents(blob);
});
