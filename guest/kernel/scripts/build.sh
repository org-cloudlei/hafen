#!/bin/sh
# Builds the guest kernel. Runs inside the build image (../Dockerfile); start it through
# `cargo xtask kernel`, which mounts:
#
#   /src    guest/kernel (read-only): linux.env, config/*.config, scripts/
#   /cache  download cache for the source tarball (target/kernel/cache)
#   /out    output directory (target/kernel/...)
#
# Optional environment: JOBS (parallel make jobs, default: all CPUs).
#
# Every build starts from a freshly extracted tree, so no state leaks between builds.
set -eu

SRC=/src
CACHE=/cache
OUT=/out
BUILD=/tmp/build

# shellcheck disable=SC1091 # linux.env is mounted at run time
. "$SRC/linux.env"

# Reproducibility: fixed locale, time zone, umask, build time, user and host. The build path
# (/tmp/build) is the same in every container, so __FILE__ strings match too.
export LC_ALL=C TZ=UTC
umask 022
export SOURCE_DATE_EPOCH
KBUILD_BUILD_TIMESTAMP="$(date -u -d "@$SOURCE_DATE_EPOCH")"
export KBUILD_BUILD_TIMESTAMP
export KBUILD_BUILD_USER=hafen KBUILD_BUILD_HOST=hafen KBUILD_BUILD_VERSION=1
export ARCH=arm64
JOBS="${JOBS:-$(nproc)}"

tarball="linux-$KERNEL_VERSION.tar.xz"
major="${KERNEL_VERSION%%.*}"

# 1. Source tarball: download once, verify the pinned SHA-256 on every build.
if [ ! -f "$CACHE/$tarball" ]; then
    echo "==> downloading $tarball"
    curl --fail --location --retry 5 --silent --show-error \
        --output "$CACHE/$tarball.part" \
        "https://cdn.kernel.org/pub/linux/kernel/v$major.x/$tarball"
    mv "$CACHE/$tarball.part" "$CACHE/$tarball"
fi
echo "$KERNEL_SHA256  $CACHE/$tarball" | sha256sum --check --strict --quiet || {
    echo "error: $tarball does not match KERNEL_SHA256 in linux.env" >&2
    rm -f "$CACHE/$tarball"
    exit 1
}

# 2. Fresh source tree.
rm -rf "$BUILD"
mkdir -p "$BUILD"
tar -xJf "$CACHE/$tarball" -C "$BUILD"
cd "$BUILD/linux-$KERNEL_VERSION"

# 3. Config: allnoconfig with our fragments forced on top. Kconfig resolves dependencies and
# defaults; options whose dependencies are missing are silently dropped, so step 4 checks them.
cat "$SRC"/config/*.config > "$BUILD/fragments.config"
make -s KCONFIG_ALLCONFIG="$BUILD/fragments.config" allnoconfig

# 4. Every option a fragment sets must end up in the final .config with exactly that value.
"$SRC/scripts/check-config.sh" "$BUILD/fragments.config" .config

# 5. Build. arch/arm64/boot/Image is uncompressed: Virtualization.framework cannot boot Image.gz.
echo "==> building Linux $KERNEL_VERSION with $JOBS jobs"
make -s -j"$JOBS" Image

mkdir -p "$OUT"
cp arch/arm64/boot/Image "$OUT/Image"
cp .config "$OUT/config"
cp System.map "$OUT/System.map"
(cd "$OUT" && sha256sum Image > Image.sha256)
echo "==> $(cat "$OUT/Image.sha256")"
echo "==> uname -v: $(strings vmlinux | grep -m1 "^Linux version $KERNEL_VERSION")"
