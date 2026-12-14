#!/bin/sh
# Builds the guest root file system image. Runs inside the build image (../Dockerfile) as root
# (device nodes); start it through `cargo xtask rootfs`, which mounts:
#
#   /src    the workspace (read-only): guest/rootfs, guest/hafen-init and its dependencies
#   /cache  cargo download cache (target/rootfs/cache)
#   /out    output directory (target/rootfs/...)
#
# Optional environment: JOBS (parallel jobs, default: all CPUs), OWNER (uid:gid that gets the
# output and the cache, default: root).
#
# Every build compiles hafen-init into a fresh target directory and stages a fresh tree, so no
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
mkdir -p "$BUILD" "$OUT"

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

# 2. The tree. Read-only at run time: every mount point hafen-init uses must already exist
# (guest/hafen-init/src/mounts.rs; /dev/pts, /dev/shm and /sys/fs/cgroup live inside other
# mounts). /dev/console is opened by the kernel for PID 1 before devtmpfs is mounted.
tree="$BUILD/rootfs"
mkdir -p "$tree"
cd "$tree"
mkdir -m 0755 dev proc sys run sbin
mkdir -m 1777 tmp
mknod -m 0600 dev/console c 5 1
install -m 0755 "$init" sbin/hafen-init
# The kernel runs /sbin/init when the command line names no init=.
ln -s hafen-init sbin/init
chmod 0755 .

# 3. The image: erofs, LZ4HC-compressed, owned by root, every timestamp SOURCE_DATE_EPOCH, a
# fixed UUID and no xattrs (the staging directory may carry some from the container's overlay).
image="$BUILD/rootfs.erofs"
mkfs.erofs --quiet -zlz4hc,level=12 -T"$SOURCE_DATE_EPOCH" --all-time -U"$ROOTFS_UUID" \
    --all-root -x-1 -L hafen-rootfs --workers="$JOBS" "$image" "$tree"
fsck.erofs "$image" >/dev/null

# 4. Outputs: the image, its checksum and a manifest of the contents (mode, size, path).
cp "$image" "$OUT/rootfs.erofs"
find . -mindepth 1 -printf '%P\t%M\t%y\t%s\t%l\n' | sort | awk -F '\t' '{
    size = ($3 == "f") ? $4 : "-"
    link = ($5 != "") ? " -> " $5 : ""
    printf "%s %9s /%s%s\n", $2, size, $1, link
}' > "$OUT/manifest.txt"
(cd "$OUT" && sha256sum rootfs.erofs > rootfs.erofs.sha256)
if [ -n "${OWNER:-}" ]; then
    chown -R "$OWNER" "$OUT" "$CACHE"
fi
echo "==> $(cat "$OUT/rootfs.erofs.sha256")"
echo "==> image: $(stat -c %s "$OUT/rootfs.erofs") bytes, hafen-init: $(stat -c %s "$init") bytes"
