# Build environment for the guest kernel. Used by `cargo xtask kernel`; not a product image.
#
# Reproducibility: the base image is pinned by digest and apt reads from a fixed
# snapshot.debian.org date, so every build gets the same compiler, binutils and pahole.
# Update both deliberately (new digest + new snapshot date) and check that the build still
# reproduces (`cargo xtask kernel --verify`).

# debian:trixie-slim (multi-arch index), 2026-11-23
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG SNAPSHOT=20261201T000000Z

# Plain HTTP because the base image has no CA certificates yet; apt verifies the signed Release
# files against the Debian archive keys in the base image. The snapshot is older than the
# Valid-Until date allows, hence check-valid-until=no.
# Packages: compiler and kernel build tools; dwarves (pahole) and libelf for BTF; python3 for
# libbpf's generated headers (resolve_btfids); curl to fetch the source tarball.
RUN rm -f /etc/apt/sources.list.d/* /etc/apt/sources.list \
 && printf '%s\n' \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/${SNAPSHOT} trixie main" \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/${SNAPSHOT} trixie-security main" \
    > /etc/apt/sources.list \
 && apt-get -o Acquire::Retries=5 update \
 && apt-get install -y --no-install-recommends \
    bc bison ca-certificates curl dwarves flex gcc libc6-dev libelf-dev make python3 \
    xz-utils \
 && rm -rf /var/lib/apt/lists/*
