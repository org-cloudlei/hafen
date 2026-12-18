#!/usr/bin/env bash
# Hafen against other Docker engines on this Mac, with `hafen bench` (bench/methodology.md,
# "Engine comparison"). Hafen is a private, disposable hafend; the other engines are the ones
# named with --engine.
#
#   bench/engine-compare.sh [options] [-- extra `hafen bench` arguments]
#
#   --engine SPEC        an engine to compare with (repeatable): orbstack, docker-desktop, colima,
#                        podman, kiri, context:<name> or name=unix:///path/docker.sock. Prefer a
#                        disposable instance where the product has one (methodology.md)
#   --suite S            latency (default), io, install or all
#   -s LIST              scenarios instead of a suite (e.g. run-api,tcp-upload)
#   -n N                 measured iterations per engine and scenario (default 30)
#   --warmup N           warm-up iterations (default 5)
#   --check              set up and verify everything, measure nothing
#   --npm-project DIR    project for npm-ci (default docs)
#   --out FILE           result document (default bench/results/compare-<UTC time>.json)
#   --hafen PATH         hafen CLI (default target/debug/hafen)
#   --hafend PATH        signed hafend (default target/debug/hafend; `cargo xtask sign`)
#   --kernel PATH        guest kernel (default $HAFEN_KERNEL, then target/kernel/Image)
#   --rootfs PATH        guest rootfs (default target/rootfs/rootfs.erofs)
#   --data-template P    data disk template (default target/rootfs/data.ext4)
#   --keep               keep the private directories (logs, test data)
#
# What it does:
#   1. Creates a socket directory /tmp/hafen-cmp.XXXXXX and a test data directory
#      ~/.hafen/bench/compare.XXXXXX (inside /Users, which every engine shares by default).
#   2. Starts its own hafend: private gRPC and Docker sockets, state database, container logs,
#      MAC file, a scratch data disk cloned from the template, and exactly one share, the test
#      data directory. The user's hafend, data disk and Docker contexts are not touched.
#   3. Runs `hafen bench --engine hafen=unix://<private socket> --engine … --baseline hafen`
#      with DOCKER_CONFIG pointing to an empty private directory, so no Docker context is read
#      or changed and the Docker CLI gets every endpoint with --host.
#   4. Stops hafend and removes both directories (unless --keep). `hafen bench` itself removes
#      exactly the containers and volumes it created (label dev.hafen.bench.run=<run id>); it
#      never removes images and pulls only by digest, so no tag is moved.
#
# Exit code: that of `hafen bench` (0 ok, 1 a scenario failed, 3 an engine is unreachable).
set -euo pipefail

cd "$(dirname "$0")/.."
engines=()
suite=latency
scenarios=
iterations=30
warmup=5
check=
npm_project=docs
out=
hafen=target/debug/hafen
hafend=target/debug/hafend
kernel=${HAFEN_KERNEL:-target/kernel/Image}
rootfs=target/rootfs/rootfs.erofs
template=target/rootfs/data.ext4
keep=
extra=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --engine) engines+=("$2"); shift 2 ;;
        --suite) suite=$2; shift 2 ;;
        -s) scenarios=$2; shift 2 ;;
        -n) iterations=$2; shift 2 ;;
        --warmup) warmup=$2; shift 2 ;;
        --check) check=1; shift ;;
        --npm-project) npm_project=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --hafen) hafen=$2; shift 2 ;;
        --hafend) hafend=$2; shift 2 ;;
        --kernel) kernel=$2; shift 2 ;;
        --rootfs) rootfs=$2; shift 2 ;;
        --data-template) template=$2; shift 2 ;;
        --keep) keep=1; shift ;;
        --) shift; extra=("$@"); break ;;
        -h|--help) sed -n '2,36p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

for f in "$hafen" "$hafend" "$kernel" "$rootfs" "$template"; do
    [[ -e $f ]] || { echo "missing $f (cargo build -p hafen-cli; cargo xtask rootfs; cargo xtask sign)" >&2; exit 2; }
done
command -v curl >/dev/null || { echo "needs curl" >&2; exit 2; }
log() { echo "[$(date +%H:%M:%S)] $*" >&2; }

mkdir -p "$HOME/.hafen/bench" bench/results
work=$(mktemp -d "$HOME/.hafen/bench/compare.XXXXXX")
run=$(mktemp -d /tmp/hafen-cmp.XXXXXX) # sockets: 104-byte limit
[[ -n $out ]] || out=bench/results/compare-$(date -u +%Y%m%dT%H%M%SZ).json
# Nothing from the user's Docker configuration: no context is read or switched.
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_API_VERSION
export DOCKER_CONFIG=$run/docker-config
mkdir -p "$DOCKER_CONFIG"
pid=
cleanup() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null && wait "$pid" 2>/dev/null || true
    fi
    if [[ -z $keep ]]; then
        rm -rf "$work" "$run"
    else
        log "kept $work and $run (hafend log: $run/hafend.log)"
    fi
}
trap cleanup EXIT

log "starting $hafend (private sockets in $run)"
args=(--socket "$run/hafend.sock" --docker-socket "$run/docker.sock" --state "$run/state/hafen.db"
    --containers-dir "$run/containers" --mac-file "$run/mac" --data-disk "$run/data.img"
    --data-template "$template" --kernel "$kernel" --rootfs "$rootfs" --console-log "$run/console.log"
    --share "$work")
HAFEN_LOG=${HAFEN_LOG:-info} "$hafend" "${args[@]}" >"$run/hafend.log" 2>&1 &
pid=$!
api() { curl -fsS --max-time 5 --unix-socket "$run/docker.sock" "http://hafen$1" >/dev/null 2>&1; }
for attempt in $(seq 600); do # the API, then containerd in the VM
    api /_ping && api /images/json && break
    kill -0 "$pid" 2>/dev/null || { tail -30 "$run/hafend.log" >&2; exit 1; }
    [[ $attempt -eq 600 ]] && { log "hafend not ready after 60 s"; tail -30 "$run/hafend.log" >&2; exit 1; }
    sleep 0.1
done

bench=(bench --engine "hafen=unix://$run/docker.sock" --baseline hafen --work-dir "$work"
    -n "$iterations" --warmup "$warmup" --npm-project "$npm_project" -o "$out")
for e in "${engines[@]+"${engines[@]}"}"; do bench+=(--engine "$e"); done
if [[ -n $scenarios ]]; then bench+=(-s "$scenarios"); else bench+=(--suite "$suite"); fi
[[ -n $check ]] && bench+=(--check)
log "hafen ${bench[*]} ${extra[*]+"${extra[*]}"}"
status=0
"$hafen" "${bench[@]}" ${extra[@]+"${extra[@]}"} || status=$?
log "result document: $out (compare again: $hafen bench versus $out)"
exit "$status"
