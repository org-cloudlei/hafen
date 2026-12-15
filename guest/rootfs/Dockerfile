# Build environment for the guest root file system. Used by `cargo xtask rootfs`; not a product
# image.
#
# Reproducibility: the base image is pinned by digest (its Rust version matches
# rust-toolchain.toml) and apt reads from a fixed snapshot.debian.org date, so every build gets
# the same compiler, linker and erofs-utils. Update the digest and the snapshot date
# deliberately and check that the build still reproduces (`cargo xtask rootfs --verify`).

# rust:1.100.1-slim-trixie (multi-arch index), 2026-11-30
FROM rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578

ARG SNAPSHOT=20261201T000000Z

# Use the image's toolchain even though /src/rust-toolchain.toml asks for host components and
# the macOS target: rustup would otherwise download them on every build.
ENV RUSTUP_TOOLCHAIN=1.100.1
ENV CC_aarch64_unknown_linux_musl=musl-gcc

# Plain HTTP because apt verifies the signed Release files against the Debian archive keys in
# the base image. The snapshot is older than the Valid-Until date allows, hence
# check-valid-until=no. Packages: erofs-utils (mkfs.erofs, fsck.erofs); curl to fetch the
# containerd release and the youki sources (scripts/build.sh verifies their pinned SHA-256);
# ca-certificates for the CA bundle the rootfs ships (/etc/ssl/certs/ca-certificates.crt, built
# by the package's update-ca-certificates; listed explicitly, not only as curl's dependency, so
# it stays when curl goes); for the self-test disk only (never in rootfs.erofs): busybox-static
# as its shell and e2fsprogs for an empty ext4 data disk image; musl-tools (`musl-gcc`) for the C
# part of hafen-init's TLS (ring), which cc-rs would otherwise look for as `aarch64-linux-musl-gcc`,
# and to build youki and the C libraries it links statically (scripts/youki.sh), with make,
# patch, gperf (libseccomp), pkg-config (libbpf-sys checks for it) and bzip2 (the elfutils
# tarball).
RUN rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list \
 && printf '%s\n' \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/${SNAPSHOT} trixie main" \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/${SNAPSHOT} trixie-security main" \
    > /etc/apt/sources.list \
 && apt-get -o Acquire::Retries=5 update \
 && apt-get install -y --no-install-recommends busybox-static bzip2 ca-certificates curl \
    e2fsprogs erofs-utils gperf make musl-tools patch pkg-config \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add aarch64-unknown-linux-musl
