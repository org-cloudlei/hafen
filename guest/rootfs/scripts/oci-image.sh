#!/bin/sh
# Usage: oci-image.sh <static busybox> <name> <output.tar>
#
# Writes a tiny OCI image (image layout, tar) for the self-test: one uncompressed layer with a
# static busybox and its applet links in /bin, /etc/passwd and /etc/group, for linux/arm64.
# `ctr images import` takes the image name from the `io.containerd.image.name` annotation.
# Deterministic: fixed timestamps, owners and order, so the self-test disk is reproducible like
# the rootfs.
set -eu

busybox="$1"
name="$2"
out="$3"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# tar <dir> <output>: a reproducible tar of the contents of <dir>.
reproducible_tar() {
    (cd "$1" && find . -mindepth 1 -printf '%P\n' | sort) > "$work/list"
    tar --create --file "$2" --directory "$1" --no-recursion --files-from "$work/list" \
        --format=posix --pax-option='exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime' \
        --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner
}
sha() { sha256sum "$1" | cut -d' ' -f1; }
size() { stat -c %s "$1"; }

# The layer.
layer="$work/layer"
mkdir -p "$layer/bin" "$layer/etc" "$layer/tmp"
install -m 0755 "$busybox" "$layer/bin/busybox"
for applet in $("$busybox" --list); do
    [ "$applet" = busybox ] || ln -s busybox "$layer/bin/$applet"
done
chmod 1777 "$layer/tmp"
# Users and groups as in a typical image, so the host can resolve `User` names (#38).
printf '%s\n' 'root:x:0:0:root:/root:/bin/sh' 'app:x:1000:1000:app:/home/app:/bin/sh' \
    'nobody:x:65534:65534:nobody:/nonexistent:/bin/false' > "$layer/etc/passwd"
printf '%s\n' 'root:x:0:root' 'wheel:x:10:root,app' 'staff:x:50:app' 'app:x:1000:' \
    'nogroup:x:65534:' > "$layer/etc/group"
chmod 0644 "$layer/etc/passwd" "$layer/etc/group"
reproducible_tar "$layer" "$work/layer.tar"
layer_sha="$(sha "$work/layer.tar")"

# Blobs: layer, config, manifest.
blobs="$work/image/blobs/sha256"
mkdir -p "$blobs"
mv "$work/layer.tar" "$blobs/$layer_sha"

# Include one filesystem entry and one metadata-only entry for the Docker history test.
printf '{"architecture":"arm64","os":"linux","config":{"Env":["PATH=/bin"],"Cmd":["/bin/sh"]},"rootfs":{"type":"layers","diff_ids":["sha256:%s"]},"history":[{"created_by":"ADD rootfs.tar /"},{"created_by":"CMD /bin/sh","empty_layer":true}]}' \
    "$layer_sha" > "$work/config.json"
config_sha="$(sha "$work/config.json")"
config_size="$(size "$work/config.json")"
mv "$work/config.json" "$blobs/$config_sha"

printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:%s","size":%s},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:%s","size":%s}]}' \
    "$config_sha" "$config_size" "$layer_sha" "$(size "$blobs/$layer_sha")" > "$work/manifest.json"
manifest_sha="$(sha "$work/manifest.json")"
manifest_size="$(size "$work/manifest.json")"
mv "$work/manifest.json" "$blobs/$manifest_sha"

# Layout: index and version marker.
printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:%s","size":%s,"platform":{"architecture":"arm64","os":"linux"},"annotations":{"io.containerd.image.name":"%s","org.opencontainers.image.ref.name":"%s"}}]}' \
    "$manifest_sha" "$manifest_size" "$name" "${name##*:}" > "$work/image/index.json"
printf '{"imageLayoutVersion":"1.0.0"}' > "$work/image/oci-layout"

chmod -R u=rwX,go=rX "$work/image"
reproducible_tar "$work/image" "$out"
