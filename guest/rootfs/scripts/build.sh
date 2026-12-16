#!/bin/sh
# Builds the guest root file system image. Runs inside the build image (../Dockerfile) as root
# (device nodes); start it through `cargo xtask rootfs`, which mounts:
#
#   /src    the workspace (read-only): guest/rootfs, guest/hafen-init and its dependencies
#   /cache  cargo and release download cache (target/rootfs/cache)
#   /out    output directory (target/rootfs/...)
#
# Outputs: rootfs.erofs (the product), its checksum and manifest, the empty ext4 data disk
# template data.ext4 (also a product: hafend clones it into ~/.hafen/vm/data.img, #113), plus
# the self-test disk selftest.erofs for the tests (`cargo xtask qemu-test`, hafen-vmm's VM
# test). Nothing of the self-test goes into rootfs.erofs.
#
# Optional environment: JOBS (parallel jobs, default: all CPUs), OWNER (uid:gid that gets the
# output and the cache, default: root).
#
# Every build compiles hafen-init into a fresh target directory and stages fresh trees, so no
# state leaks between builds.
set -eu

SRC=/src
ROOTFS="$SRC/guest/rootfs"
CACHE=/cache
OUT=/out
BUILD=/tmp/build
TARGET=aarch64-unknown-linux-musl

# shellcheck disable=SC1091 # rootfs.env is mounted at run time
. "$ROOTFS/rootfs.env"

# Reproducibility: fixed locale, time zone, umask and build time. Source, cargo home and target
# directory have the same paths in every container, so paths embedded in the binary match too.
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH
umask 022
JOBS="${JOBS:-$(nproc)}"

rm -rf "$BUILD"
mkdir -p "$BUILD" "$OUT" "$CACHE/downloads"

# fetch <url> <sha256>: downloads into the cache once, verifies the pinned checksum every time
# and prints the cached path.
fetch() {
    file="$CACHE/downloads/${1##*/}"
    if [ ! -f "$file" ]; then
        echo "==> downloading ${1##*/}" >&2
        curl --fail --location --retry 5 --silent --show-error --output "$file.part" "$1"
        mv "$file.part" "$file"
    fi
    echo "$2  $file" | sha256sum --check --strict --quiet || {
        echo "error: ${1##*/} does not match its pinned SHA-256 in rootfs.env" >&2
        rm -f "$file"
        exit 1
    }
    echo "$file"
}

# 1. hafen-init: the same profile and target as `cargo xtask guest`, built from the locked
# dependency graph. Static (crt-static from .cargo/config.toml); symbols are kept so panics and
# backtraces stay readable, debug info is dropped.
echo "==> building hafen-init with $JOBS jobs"
(
    cd "$SRC"
    CARGO_HOME="$CACHE/cargo" CARGO_TARGET_DIR="$BUILD/target" \
        CARGO_PROFILE_DIST_STRIP=debuginfo \
        cargo build --locked --quiet --jobs "$JOBS" \
        --package hafen-init --target "$TARGET" --profile dist
)
init="$BUILD/target/$TARGET/dist/hafen-init"

# 2. containerd: the official static arm64 release, pinned by version and SHA-256. youki: the
# official source, pinned the same way, built with two patches (scripts/youki.sh, #36 and #119).
releases="$BUILD/releases"
mkdir -p "$releases/containerd"
tar -xzf "$(fetch "https://github.com/containerd/containerd/releases/download/v$CONTAINERD_VERSION/containerd-static-$CONTAINERD_VERSION-linux-arm64.tar.gz" "$CONTAINERD_SHA256")" \
    -C "$releases/containerd"
# shellcheck source=youki.sh
. "$ROOTFS/scripts/youki.sh"
youki=$(build_youki)
# buildkitd only: the official static arm64 release, pinned the same way (#52).
mkdir -p "$releases/buildkit"
tar -xzf "$(fetch "https://github.com/moby/buildkit/releases/download/v$BUILDKIT_VERSION/buildkit-v$BUILDKIT_VERSION.linux-arm64.tar.gz" "$BUILDKIT_SHA256")" \
    -C "$releases/buildkit" bin/buildkitd

# 3. The tree. Read-only at run time: every mount point hafen-init uses must already exist
# (guest/hafen-init/src/mounts.rs; /dev/pts, /dev/shm and /sys/fs/cgroup live inside other
# mounts, /run/containerd, /run/buildkit, /var/lib/containerd and /var/lib/buildkit inside /run
# and /var/lib). /dev/console is
# opened by the kernel for PID 1 before devtmpfs is mounted.
tree="$BUILD/rootfs"
mkdir -p "$tree"
cd "$tree"
mkdir -m 0755 dev proc sys run sbin usr usr/bin etc etc/buildkit etc/containerd etc/ssl \
    etc/ssl/certs var var/lib
mkdir -m 1777 tmp
# Mount point of the default virtiofs share: macOS's /Users at the same path (hafend --share).
mkdir -m 0755 Users
mknod -m 0600 dev/console c 5 1
install -m 0755 "$init" sbin/hafen-init
# The kernel runs /sbin/init when the command line names no init=.
ln -s hafen-init sbin/init
# containerd, the runc v2 shim it starts per container, and youki as the OCI runtime. The
# shim runs `runc` from PATH; the link makes youki the only runtime (ADR-006).
install -m 0755 "$releases/containerd/bin/containerd" usr/bin/containerd
install -m 0755 "$releases/containerd/bin/containerd-shim-runc-v2" \
    usr/bin/containerd-shim-runc-v2
install -m 0755 "$youki" usr/bin/youki
ln -s youki usr/bin/runc
install -m 0644 "$ROOTFS/files/etc/containerd/config.toml" etc/containerd/config.toml
# buildkitd with its containerd worker (#52), started by hafen-init on demand.
install -m 0755 "$releases/buildkit/bin/buildkitd" usr/bin/buildkitd
install -m 0644 "$ROOTFS/files/etc/buildkit/buildkitd.toml" etc/buildkit/buildkitd.toml
# Networking (hafen-init configures the uplink by DHCP): the resolver configuration is written
# at run time into the tmpfs on /run, the root stays read-only. containerd (Go) reads
# /etc/hosts, /etc/resolv.conf and the CA bundle for registry pulls over HTTPS.
install -m 0644 "$ROOTFS/files/etc/hosts" etc/hosts
ln -s /run/resolv.conf etc/resolv.conf
# A container engine can inject its own local roots into the builder's live trust store.
# Generate a separate bundle from Debian's enabled roots and check exactly what we ship.
mkdir "$BUILD/certs" "$BUILD/empty"
update-ca-certificates --etccertsdir "$BUILD/certs" \
    --localcertsdir "$BUILD/empty" --hooksdir "$BUILD/empty"
install -m 0644 "$BUILD/certs/ca-certificates.crt" etc/ssl/certs/ca-certificates.crt
echo "$CA_BUNDLE_SHA256  etc/ssl/certs/ca-certificates.crt" | sha256sum --check --strict --quiet
chmod 0755 .

# erofs <tree> <image> <label> <uuid>: LZ4HC-compressed, owned by root, every timestamp
# SOURCE_DATE_EPOCH, a fixed UUID and no xattrs (the staging directory may carry some from the
# container's overlay).
erofs() {
    mkfs.erofs --quiet -zlz4hc,level=12 -T"$SOURCE_DATE_EPOCH" --all-time -U"$4" \
        --all-root -x-1 -L "$3" --workers="$JOBS" "$2" "$1"
    fsck.erofs "$2" >/dev/null
}

# 4. The image.
erofs "$tree" "$BUILD/rootfs.erofs" hafen-rootfs "$ROOTFS_UUID"

# 5. The self-test disk (tests only): its script, busybox as its shell and tools, ctr from the
# same containerd release, and a tiny OCI image to import (scripts/oci-image.sh).
selftest="$BUILD/selftest"
mkdir -p "$selftest/bin" "$selftest/images"
install -m 0755 "$ROOTFS/selftest/run" "$selftest/run"
install -m 0644 "$ROOTFS/selftest/seccomp-default.json" "$selftest/seccomp-default.json"
install -m 0755 /bin/busybox "$selftest/bin/busybox"
for applet in $(/bin/busybox --list); do
    [ "$applet" = busybox ] || ln -s busybox "$selftest/bin/$applet"
done
install -m 0755 "$releases/containerd/bin/ctr" "$selftest/bin/ctr"
"$ROOTFS/scripts/oci-image.sh" /bin/busybox hafen.test/selftest:1 \
    "$selftest/images/selftest.tar"
chmod 0755 "$selftest"
erofs "$selftest" "$BUILD/selftest.erofs" hafen-selftest "$SELFTEST_UUID"

# 6. The empty ext4 data disk template (sparse, 1 GiB): hafend clones it on first start, makes
# the clone as large as configured and attaches it with `hafen.data=`; hafen-init grows the file
# system to the disk online (#113). The tests attach it as it is. Fixed UUID, hash seed and
# time, so it is reproducible too. Every Hafen installation starts from the same UUID; nothing
# looks the disk up by it (the host names the device on the command line).
rm -f "$BUILD/data.ext4"
E2FSPROGS_FAKE_TIME="$SOURCE_DATE_EPOCH" mke2fs -q -F -t ext4 -L hafen-data -U "$DATA_UUID" \
    -E "root_owner=0:0,hash_seed=$DATA_UUID,lazy_itable_init=0,lazy_journal_init=0" \
    "$BUILD/data.ext4" 1G

# 7. Outputs: the images, checksums and a manifest of the rootfs contents (mode, size, path).
cp "$BUILD/rootfs.erofs" "$BUILD/selftest.erofs" "$OUT/"
# The self-test image on its own, for host-side tests that import it through containerd's API.
cp "$selftest/images/selftest.tar" "$OUT/"
cp --sparse=always "$BUILD/data.ext4" "$OUT/"
(cd "$tree" && find . -mindepth 1 -printf '%P\t%M\t%y\t%s\t%l\n') | sort | awk -F '\t' '{
    size = ($3 == "f") ? $4 : "-"
    link = ($5 != "") ? " -> " $5 : ""
    printf "%s %9s /%s%s\n", $2, size, $1, link
}' > "$OUT/manifest.txt"
(cd "$OUT" && sha256sum rootfs.erofs > rootfs.erofs.sha256)
(cd "$OUT" && sha256sum data.ext4 > data.ext4.sha256)
(cd "$OUT" && sha256sum selftest.erofs selftest.tar > selftest.sha256)
if [ -n "${OWNER:-}" ]; then
    chown -R "$OWNER" "$OUT" "$CACHE"
fi
echo "==> $(cat "$OUT/rootfs.erofs.sha256")"
echo "==> rootfs.erofs: $(stat -c %s "$OUT/rootfs.erofs") bytes, hafen-init: $(stat -c %s "$init") bytes"
echo "==> selftest.erofs: $(stat -c %s "$OUT/selftest.erofs") bytes"
