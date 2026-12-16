#!/usr/bin/env bash
# Build exercise (#52) through the real `docker` CLI and `docker buildx` against a running
# hafend: BuildKit in the guest behind the Docker API's /grpc, /session and /build.
#
#   tests/build/buildx.sh --docker-host unix:///path/to/docker.sock [--base-image <oci.tar>]
#                         [--base-name <name>] [--no-run] [--keep]
#
# Checks, in order:
#   1. buildx's default builder is the engine's BuildKit (docker driver), with multi-platform
#      support (the containerd image store).
#   2. `docker buildx build --load` with a RUN step: the image is in the engine's store with its
#      label, the step's output is in the progress, and (unless --no-run) a container of it runs.
#   3. The same build again: every step comes from the cache.
#   4. Multi-platform: `--platform linux/arm64,linux/amd64` with a cross-platform stage (no
#      emulation: the RUN step runs on the build platform). The image is one index with both
#      platforms (`docker save`), and the local exporter writes each platform's file through the
#      client's session.
#   5. Reproducible: two `--no-cache` multi-platform builds with SOURCE_DATE_EPOCH and
#      rewrite-timestamp give the same image digest.
#   6. The legacy builder (`DOCKER_BUILDKIT=0 docker build`, POST /build version 1): its text
#      progress, `Successfully built`/`Successfully tagged`, `-q` printing only the image ID.
#   7. A failing RUN step fails the build with BuildKit's error; an interrupted build is
#      cancelled (buildx history records it as canceled).
#   8. `docker buildx prune` (BuildKit's API) and the classic `docker builder prune`
#      (POST /build/prune) report what they reclaimed; the engine published image `create`/`tag`
#      and `builder` `prune` events.
#
# Choose a disposable Hafen socket. Both prune commands delete the engine's entire build cache.
# DOCKER_HOST is set for this process only and every buildx call names the `default` builder.
# No context or builder is selected globally. Nothing is pulled: the base image
# is loaded from --base-image (default: target/rootfs/selftest.tar from `cargo xtask rootfs`,
# named hafen.test/selftest:1; any OCI or `docker save` tar with a busybox works with
# --base-name). Images are named hafen-e2e-build-<pid>/… and removed at the end (--keep keeps
# them), the build cache is pruned. --no-run skips running containers (for an engine without a
# container runtime, such as the Linux harness in crates/hafen-api-docker/tests/buildkit.rs).
# Needs bash, the docker CLI with the buildx plugin, tar and python3.
# Exit codes: 0 every check passed, 1 a check failed, 2 usage or setup error.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
docker_host=
base_image=$root/target/rootfs/selftest.tar
base_name=hafen.test/selftest:1
run=1
keep=0
while [[ $# -gt 0 ]]; do
    case $1 in
        --docker-host) docker_host=$2; shift 2 ;;
        --base-image) base_image=$2; shift 2 ;;
        --base-name) base_name=$2; shift 2 ;;
        --no-run) run=0; shift ;;
        --keep) keep=1; shift ;;
        -h | --help) sed -n '2,38p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

say() { echo "build: $*" >&2; }
fail() { say "FAILED: $*"; exit 1; }
command -v docker >/dev/null || { say "setup: no docker CLI on PATH"; exit 2; }
command -v python3 >/dev/null || { say "setup: no python3 on PATH"; exit 2; }
[[ $docker_host == unix:///* ]] || { say "setup: pass --docker-host for a disposable Hafen socket (prunes all build cache)"; exit 2; }
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH BUILDX_BUILDER BUILDKIT_HOST
export DOCKER_HOST=$docker_host
name=$(docker version --format '{{.Server.Platform.Name}}') || { say "setup: no engine at $DOCKER_HOST"; exit 2; }
[[ $name == Hafen* ]] || { say "setup: refusing to prune a non-Hafen engine at $DOCKER_HOST"; exit 2; }
docker buildx version >/dev/null 2>&1 || { say "setup: no docker buildx plugin"; exit 2; }
[[ -f $base_image ]] || { say "setup: no base image $base_image (cargo xtask rootfs)"; exit 2; }

prefix=hafen-e2e-build-$$
work=$(mktemp -d)
start=$(date +%s)
cleanup() {
    if [[ $keep == 0 ]]; then
        docker image ls --format '{{.Repository}}:{{.Tag}}' | grep "^$prefix/" |
            xargs docker image rm --force >/dev/null 2>&1 || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
buildx() { docker buildx build --builder default "$@"; }

say "0/8 load the base image $base_name"
docker load --input "$base_image" >/dev/null || fail "docker load $base_image"
docker image inspect "$base_name" >/dev/null || fail "$base_name is not in the store after load"

say "1/8 default builder"
inspect=$(docker buildx inspect --builder default --bootstrap)
echo "$inspect" | grep -Eq '^Driver: +docker$' || fail "default builder: $inspect"
echo "$inspect" | grep -q 'linux/' || fail "no platforms: $inspect"
docker buildx version >&2

say "2/8 build with a RUN step"
mkdir -p "$work/run"
cat > "$work/run/Dockerfile" <<EOF
FROM $base_name
ARG MESSAGE=from-hafen
RUN echo "built \$MESSAGE" > /built && cat /built
LABEL org.hafen.test=build
EOF
buildx --progress=plain --tag "$prefix/run:1" --load "$work/run" > "$work/run.log" 2>&1 ||
    { cat "$work/run.log" >&2; fail "buildx build"; }
grep -q 'built from-hafen' "$work/run.log" || fail "the RUN step's output is not in the progress"
label=$(docker image inspect --format '{{index .Config.Labels "org.hafen.test"}}' "$prefix/run:1") ||
    { cat "$work/run.log" >&2; fail "docker image inspect of the built image"; }
[[ $label == build ]] || fail "label org.hafen.test is '$label'"
if [[ $run == 1 ]]; then
    out=$(docker run --rm "$prefix/run:1" cat /built) || fail "docker run of the built image"
    [[ $out == "built from-hafen" ]] || fail "the container read '$out'"
fi

say "3/8 the same build again comes from the cache"
buildx --progress=plain --tag "$prefix/run:1" --load "$work/run" > "$work/cached.log" 2>&1 ||
    { cat "$work/cached.log" >&2; fail "second build"; }
grep -q 'RUN echo' "$work/cached.log" || fail "no RUN step in the second build's progress"
grep -A1 'RUN echo' "$work/cached.log" | grep -q CACHED ||
    { cat "$work/cached.log" >&2; fail "the RUN step was not cached"; }

say "4/8 multi-platform build"
mkdir -p "$work/multi"
cat > "$work/multi/Dockerfile" <<EOF
FROM --platform=\$BUILDPLATFORM $base_name AS build
ARG TARGETPLATFORM
RUN echo "\$TARGETPLATFORM" > /platform
FROM scratch
COPY --from=build /platform /platform
COPY data /data
EOF
echo "same bytes every time" > "$work/multi/data"
touch -t 202001010000 "$work/multi/data"
platforms=linux/arm64,linux/amd64
buildx --progress=plain --platform $platforms --provenance=false --tag "$prefix/multi:1" --load \
    "$work/multi" > "$work/multi.log" 2>&1 || { cat "$work/multi.log" >&2; fail "multi-platform build"; }
mkdir -p "$work/saved"
docker save "$prefix/multi:1" | tar -x -C "$work/saved" || fail "docker save of the multi-platform image"
python3 - "$work/saved" <<'EOF' || fail "the saved image lacks a platform"
import json, os, sys
layout = sys.argv[1]
def blob(digest):
    algorithm, hex = digest.split(":")
    return json.load(open(os.path.join(layout, "blobs", algorithm, hex)))
# `docker save` writes the image's own index as the layout's manifest: follow nested indexes.
platforms, pending = set(), list(json.load(open(os.path.join(layout, "index.json")))["manifests"])
while pending:
    entry = pending.pop()
    if entry["mediaType"].endswith(("image.index.v1+json", "manifest.list.v2+json")):
        pending.extend(blob(entry["digest"])["manifests"])
    elif "platform" in entry:
        blob(entry["digest"])  # the platform's manifest is in the archive
        platforms.add(f'{entry["platform"]["os"]}/{entry["platform"]["architecture"]}')
if not {"linux/arm64", "linux/amd64"} <= platforms:
    sys.exit(f"platforms in the saved image: {sorted(platforms)}")
EOF
buildx --progress=plain --platform $platforms --output "type=local,dest=$work/out" "$work/multi" \
    > "$work/local.log" 2>&1 || { cat "$work/local.log" >&2; fail "local export"; }
for platform in linux/arm64 linux/amd64; do
    file=$work/out/${platform//\//_}/platform
    [[ $(cat "$file") == "$platform" ]] || fail "$file: '$(cat "$file" 2>/dev/null)'"
done

say "5/8 reproducible multi-platform build"
# rewrite-timestamp clamps the layers' file times to SOURCE_DATE_EPOCH; the pause makes sure the
# RUN step's file gets another time in each build.
for n in 1 2; do
    [[ $n == 1 ]] || sleep 1.1
    SOURCE_DATE_EPOCH=0 buildx --progress=plain --no-cache --platform $platforms \
        --provenance=false --metadata-file "$work/meta$n.json" --tag "$prefix/repro:$n" \
        --output type=docker,rewrite-timestamp=true "$work/multi" > "$work/repro$n.log" 2>&1 ||
        { cat "$work/repro$n.log" >&2; fail "build $n"; }
done
digest() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["containerimage.digest"])' "$1"; }
[[ $(digest "$work/meta1.json") == "$(digest "$work/meta2.json")" ]] ||
    fail "digests differ: $(digest "$work/meta1.json") vs $(digest "$work/meta2.json")"
say "  digest $(digest "$work/meta1.json")"

say "6/8 legacy builder (POST /build version 1)"
DOCKER_BUILDKIT=0 docker build --tag "$prefix/legacy:1" "$work/run" > "$work/legacy.log" 2>&1 ||
    { cat "$work/legacy.log" >&2; fail "legacy build"; }
grep -q '^Successfully built [0-9a-f]\{12\}$' "$work/legacy.log" ||
    { cat "$work/legacy.log" >&2; fail "no 'Successfully built'"; }
grep -q "^Successfully tagged $prefix/legacy:1$" "$work/legacy.log" || fail "no 'Successfully tagged'"
docker image inspect "$prefix/legacy:1" >/dev/null || fail "the legacy build's image is missing"
id=$(DOCKER_BUILDKIT=0 docker build --quiet --tag "$prefix/quiet:1" "$work/run" 2>/dev/null) ||
    fail "legacy build -q"
[[ $id =~ ^sha256:[0-9a-f]{64}$ ]] || fail "legacy build -q printed '$id'"

say "7/8 failure and cancellation"
mkdir -p "$work/fail" "$work/slow"
printf 'FROM %s\nRUN echo failing; exit 3\n' "$base_name" > "$work/fail/Dockerfile"
if buildx --progress=plain "$work/fail" > "$work/fail.log" 2>&1; then
    fail "a failing RUN step built"
fi
grep -q 'exit code: 3' "$work/fail.log" || { cat "$work/fail.log" >&2; fail "no exit code in the error"; }
printf 'FROM %s\nRUN echo sleeping; sleep 120\n' "$base_name" > "$work/slow/Dockerfile"
# Its own process group, as a terminal's foreground job, so SIGINT reaches the CLI and its
# buildx plugin together, as Ctrl-C does (a non-interactive shell's background jobs ignore it).
set -m
docker buildx build --builder default --progress=plain --no-cache "$work/slow" \
    > "$work/slow.log" 2>&1 &
pid=$!
set +m
for _ in $(seq 300); do grep -q sleeping "$work/slow.log" && break; sleep 0.1; done
grep -q sleeping "$work/slow.log" || { kill -- -$pid; fail "the slow build did not start"; }
kill -INT -- -$pid
for _ in $(seq 150); do kill -0 $pid 2>/dev/null || break; sleep 0.1; done
if kill -0 $pid 2>/dev/null; then kill -9 -- -$pid; fail "buildx did not end after SIGINT"; fi
wait $pid && fail "an interrupted build succeeded" || true
# The newest build record is the interrupted one, its error BuildKit's `Canceled`.
record=""
for _ in $(seq 100); do
    ref=$(docker buildx history ls --builder default --format '{{.Ref}}' 2>/dev/null | head -1)
    record=$(docker buildx history inspect --builder default "$ref" 2>/dev/null || true)
    echo "$record" | grep -Eq '^Status:[[:space:]]+Canceled$' && break
    sleep 0.1
done
echo "$record" | grep -Eq '^Name:[[:space:]]+slow$' &&
    echo "$record" | grep -Eq '^Status:[[:space:]]+Canceled$' ||
    { echo "$record" >&2; fail "the interrupted build is not recorded as canceled"; }

say "8/8 prune and events"
prune=$(docker buildx prune --builder default --all --force) || fail "docker buildx prune"
echo "$prune" | grep -q '^Total:' || fail "buildx prune output: $prune"
prune=$(DOCKER_BUILDKIT=0 docker builder prune --all --force) || fail "docker builder prune"
echo "$prune" | grep -q '^Total reclaimed space:' || fail "builder prune output: $prune"
# Until the next second: `--until` is a whole second, the prunes happened within this one.
events=$(docker events --since "$start" --until "$(($(date +%s) + 1))" \
    --format '{{.Type}} {{.Action}} {{index .Actor.Attributes "name"}}')
echo "$events" | grep -q "^image tag $prefix/run:1$" || { echo "$events" >&2; fail "no image tag event"; }
echo "$events" | grep -q '^image create sha256:' || fail "no image create event"
echo "$events" | grep -q '^builder prune' || fail "no builder prune event"

say "every check passed"
