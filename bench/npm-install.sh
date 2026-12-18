#!/usr/bin/env bash
# Real `npm ci` on a bind mount: native on the Mac vs. the same Node/npm in a container on hafend
# (SLO "Bind mount, `npm install` on a large repo ≤ 1.5× native", PLAN.md chapter 4; issue #43).
#
#   bench/npm-install.sh [options]
#
#   --project DIR        package.json + package-lock.json (+ .npmrc) to install (default: docs)
#   --image REF          container image with the same Node/npm as the host (default: pinned
#                        node:26.15.0-bookworm-slim, by its index digest)
#   -n N                 measured samples per side (default 10)
#   --warmup N           unmeasured rounds before them (default 1)
#   --settle S           seconds to wait after removing a tree, so the file change bridge is
#                        quiet before the next sample (default 3)
#   --hafend PATH        signed hafend to start (default target/debug/hafend; `cargo xtask sign`)
#   --kernel PATH        guest kernel (default $HAFEN_KERNEL, then target/kernel/Image)
#   --rootfs PATH        guest rootfs (default target/rootfs/rootfs.erofs)
#   --data-template P    data disk template (default target/rootfs/data.ext4)
#   --native-platform P  `linux` (default): the native install selects the container's
#                        platform-specific packages (`--os linux --cpu arm64 --libc glibc`), so
#                        both sides write the same tree; `host`: the Mac's own packages
#   --hafend-arg ARG     extra argument for hafend (repeatable, e.g. --no-file-events)
#   --guest-sh CMD       run CMD once in a --privileged container before the samples (for
#                        experiments, e.g. writing /sys/module/fuse/parameters/...)
#   --variant NAME=CMD   A/B guest settings in one VM (repeatable): every round runs the native
#                        sample, then one container sample per variant, each after CMD ran in a
#                        --privileged container; sides are reported as `container:NAME`
#   --modules-volume     also measure the usual workaround as its own side, `container-volume`:
#                        the project bind-mounted, node_modules in a named volume
#                        (-v "$PWD:/app" -v modules:/app/node_modules). Not the bind mount SLO:
#                        node_modules is then on the VM's disk, not on the Mac
#   --out FILE           write the samples and the summary as JSON
#   --trace FILE         after the samples, one more container run (unmeasured, --privileged)
#                        with the guest's fuse_request_send/end tracepoints on; the raw trace
#                        goes to FILE, its per-opcode summary (bench/fuse-trace.js) to stderr
#   --keep               keep the temporary directories
#
# What it does (everything below ~/.hafen/bench/npm.XXXXXX, removed at the end):
#   1. Copies the project's package.json, package-lock.json and .npmrc into trees on the same
#      APFS volume: `native/app`, `share/app` and `share/vol/app` (for --modules-volume). The
#      originals are never written.
#   2. Warms an npm cache once with online `npm ci`s (untimed) for the Mac's and the container's
#      platform packages. The container gets a byte-identical copy of that cache in a named
#      volume (its own disk, like ~/.npm is the Mac's): no sample downloads anything (`--offline`
#      would silently skip an optional package missing from the cache).
#   3. Starts its own hafend (own sockets, state database, logs, MAC file, scratch data disk)
#      with exactly one share, `share/`, and the file change bridge on (as by default).
#   4. Starts one container (`--network none`) with `share/app` bind-mounted at /app and runs
#      every container sample in it with `docker exec` (with --modules-volume a second one with
#      `share/vol/app` at /app and a named volume at /app/node_modules, emptied in the
#      container before each of its samples).
#   5. Per round, natively and in the container (alternating, native first): remove
#      node_modules natively (untimed), wait --settle seconds, then time
#      `npm ci --offline --ignore-scripts --no-audit --no-fund` from the same Node timer on both
#      sides (spawn of npm until it exits). The resulting trees are compared after every sample
#      (paths, types, sizes, modes, link targets, SHA-256 of every file's content; untimed):
#      with the default --native-platform both sides must produce the same tree, else every
#      sample of a side must.
#
# Node and npm must have the same versions on both sides (checked). Progress goes to stderr, a
# summary line of JSON to stdout. Method and results: bench/methodology.md and bench/fs.md.
set -euo pipefail

cd "$(dirname "$0")/.."
project=docs
image=docker.io/library/node@sha256:4a5807762790d6e489c993634938788d597859e636be4c5219f4f3690119ba2f
samples=10
warmup=1
settle=3
hafend=target/debug/hafend
kernel=${HAFEN_KERNEL:-target/kernel/Image}
rootfs=target/rootfs/rootfs.erofs
template=target/rootfs/data.ext4
extra=()
out=
keep=
trace=
platform=linux
guest_sh=
variant_names=()
modules_volume=
variant_cmds=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --project) project=$2; shift 2 ;;
        --image) image=$2; shift 2 ;;
        -n) samples=$2; shift 2 ;;
        --warmup) warmup=$2; shift 2 ;;
        --settle) settle=$2; shift 2 ;;
        --hafend) hafend=$2; shift 2 ;;
        --kernel) kernel=$2; shift 2 ;;
        --rootfs) rootfs=$2; shift 2 ;;
        --data-template) template=$2; shift 2 ;;
        --hafend-arg) extra+=("$2"); shift 2 ;;
        --out) out=$2; shift 2 ;;
        --trace) trace=$2; shift 2 ;;
        --native-platform) platform=$2; shift 2 ;;
        --guest-sh) guest_sh=$2; shift 2 ;;
        --modules-volume) modules_volume=1; shift ;;
        --variant) variant_names+=("${2%%=*}"); variant_cmds+=("${2#*=}"); shift 2 ;;
        --keep) keep=1; shift ;;
        -h|--help) sed -n '2,59p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

for f in "$hafend" "$kernel" "$rootfs" "$template" "$project/package.json" "$project/package-lock.json"; do
    [[ -e $f ]] || { echo "missing $f" >&2; exit 2; }
done
command -v docker >/dev/null || { echo "needs the docker CLI" >&2; exit 2; }
command -v node >/dev/null || { echo "needs node and npm on the host" >&2; exit 2; }
log() { echo "[$(date +%H:%M:%S)] $*" >&2; }

mkdir -p "$HOME/.hafen/bench"
root=$(mktemp -d "$HOME/.hafen/bench/npm.XXXXXX")
run=$(mktemp -d /tmp/hafen-npm.XXXXXX) # sockets: 104-byte limit
# DOCKER_CONTEXT takes precedence over DOCKER_HOST, even during cleanup.
unset DOCKER_CONTEXT DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_API_VERSION
export DOCKER_CONFIG=$run/docker-config
export DOCKER_HOST=unix://$run/docker.sock
volume=hafen-bench-npm-cache
container=hafen-bench-npm
modules=hafen-bench-npm-modules
pid=
cleanup() {
    if [[ -n $pid ]]; then
        docker rm -f "$container" "$container-volume" >/dev/null 2>&1 || true
        kill -TERM "$pid" 2>/dev/null && wait "$pid" 2>/dev/null || true
    fi
    if [[ -z $keep ]]; then
        rm -rf "$root" "$run"
    else
        log "kept $root and $run"
    fi
}
trap cleanup EXIT
mkdir -p "$DOCKER_CONFIG"

# 1. Input trees.
for side in native share share/vol; do
    mkdir -p "$root/$side/app"
    for f in package.json package-lock.json .npmrc; do
        [[ -e $project/$f ]] && cp "$project/$f" "$root/$side/app/"
    done
done
lock_sha=$(shasum -a 256 "$project/package-lock.json" | cut -d' ' -f1)
packages=$(grep -c '"resolved"' "$project/package-lock.json" || true)

# The timer and the tree manifest are the same Node code on both sides.
timer='const {spawnSync} = require("child_process"), fs = require("fs");
// Linux only: busy share of all CPUs during the run (/proc/stat), to see whether the guest
// vCPUs are a limit.
const cpu = () => { try { const f = fs.readFileSync("/proc/stat", "utf8").split("\n")[0]
  .split(/ +/).slice(1).map(Number); return {all: f.reduce((a, b) => a + b, 0), idle: f[3] + f[4]}; }
  catch { return null; } };
const c0 = cpu(), t0 = process.hrtime.bigint();
const r = spawnSync("npm", process.argv.slice(1), {stdio: ["ignore", "ignore", "inherit"]});
const ms = Number(process.hrtime.bigint() - t0) / 1e6, c1 = cpu();
const out = {ms, status: r.status};
if (c0 && c1) out.cpu_busy = +(1 - (c1.idle - c0.idle) / (c1.all - c0.all)).toFixed(2);
console.log(JSON.stringify(out));
process.exit(r.status === null ? 1 : r.status);'
manifest='const fs = require("fs"), path = require("path"), crypto = require("crypto");
const top = process.argv[1], lines = []; let files = 0, dirs = 0, links = 0, bytes = 0;
(function walk(d) {
  for (const e of fs.readdirSync(d).sort()) {
    const p = path.join(d, e), r = path.relative(top, p), s = fs.lstatSync(p);
    const m = (s.mode & 0o7777).toString(8);
    if (s.isSymbolicLink()) { links++; lines.push(`l ${r} ${fs.readlinkSync(p)}`); }
    else if (s.isDirectory()) { dirs++; lines.push(`d ${r} ${m}`); walk(p); }
    else { files++; bytes += s.size;
      const h = crypto.createHash("sha256").update(fs.readFileSync(p)).digest("hex");
      lines.push(`f ${r} ${m} ${s.size} ${h}`); }
  }
})(top);
if (process.argv[2]) fs.writeFileSync(process.argv[2], lines.join("\n") + "\n");
const sha = crypto.createHash("sha256").update(lines.join("\n")).digest("hex");
console.log(JSON.stringify({files, dirs, links, bytes, sha}));'
npm_args=(ci --offline --ignore-scripts --no-audit --no-fund --no-update-notifier --loglevel=error)

# 2. Warm npm cache (online, untimed).
linux=(--os linux --cpu arm64 --libc glibc)
case $platform in
    linux) native_args=("${linux[@]}") ;;
    host) native_args=() ;;
    *) echo "--native-platform: linux or host" >&2; exit 2 ;;
esac
log "warming the npm cache natively ($packages packages, lock $lock_sha)"
for p in host linux; do
    sel=(); [[ $p == linux ]] && sel=("${linux[@]}")
    (cd "$root/native/app" && npm ci --ignore-scripts --no-audit --no-fund --no-update-notifier \
        --loglevel=error --cache "$root/cache" ${sel[@]+"${sel[@]}"} >/dev/null)
    rm -rf "$root/native/app/node_modules"
done

# 3. hafend.
log "starting $hafend"
args=(--socket "$run/hafend.sock" --docker-socket "$run/docker.sock" --state "$run/state/hafen.db"
    --containers-dir "$run/containers" --mac-file "$run/mac" --data-disk "$run/data.img"
    --data-template "$template" --kernel "$kernel" --rootfs "$rootfs" --console-log "$run/console.log"
    --share "$root/share" "${extra[@]}")
HAFEN_LOG=${HAFEN_LOG:-info} "$hafend" "${args[@]}" >"$run/hafend.log" 2>&1 &
pid=$!
for _ in $(seq 600); do
    docker info >/dev/null 2>&1 && break
    kill -0 "$pid" 2>/dev/null || { cat "$run/hafend.log" >&2; exit 1; }
    sleep 0.1
done
log "pulling $image"
for attempt in $(seq 30); do # until containerd in the VM answers
    docker pull --quiet "$image" >/dev/null 2>&1 && break
    if [[ $attempt -eq 30 ]]; then
        docker pull "$image" || true
        tail -20 "$run/hafend.log" >&2
        exit 1
    fi
    sleep 2
done

# The container's cache: a copy of the native one, in a volume (guest disk).
cp -R "$root/cache" "$root/share/seed"
docker volume create "$volume" >/dev/null
docker run --rm --network none -v "$root/share/seed:/seed:ro" -v "$volume:/root/.npm" "$image" \
    cp -a /seed/. /root/.npm/
rm -rf "$root/share/seed"

if [[ -n $guest_sh ]]; then
    log "guest setup: $guest_sh"
    docker run --rm --privileged --network none "$image" sh -ec "$guest_sh" >&2
fi

# 4. The container.
docker run -d --name "$container" --network none -v "$root/share/app:/app" -v "$volume:/root/.npm" \
    -w /app "$image" sleep infinity >/dev/null
if [[ -n $modules_volume ]]; then
    docker volume create "$modules" >/dev/null
    docker run -d --name "$container-volume" --network none -v "$root/share/vol/app:/app" \
        -v "$modules:/app/node_modules" -v "$volume:/root/.npm" -e TIMER="$timer" \
        -e MANIFEST="$manifest" -w /app "$image" sleep infinity >/dev/null
fi
host_versions="$(node -v) $(npm -v)"
guest_versions="$(docker exec "$container" node -v) $(docker exec "$container" npm -v)"
if [[ $host_versions != "$guest_versions" ]]; then
    echo "Node/npm differ: host $host_versions, container $guest_versions" >&2
    exit 1
fi
log "node/npm $host_versions on both sides"

guest() { docker run --rm --privileged --network none "$image" sh -ec "$1" >&2; }
sample() { # side → one JSON object
    local side=$1 dir result tree
    if [[ $side == container-volume ]]; then
        # node_modules lives in the volume: empty it in the container (the mount point stays)
        # and list it there, into a file on the bind mount. One exec per sample: emptying,
        # settling, the timed install and the listing run in one shell, only npm is timed.
        dir=$root/share/vol/app
        result=$(docker exec "$container-volume" sh -ec '
            find /app/node_modules -mindepth 1 -delete
            sleep "$1"; shift
            node -e "$TIMER" "$@"
            node -e "$MANIFEST" /app/node_modules /app/.tree.txt >/app/.tree.json' \
            sh "$settle" "${npm_args[@]}" 2>&1) || { echo "$result" >&2; return 1; }
        result=$(tail -1 <<<"$result")
        tree=$(cat "$dir/.tree.json")
        mv "$dir/.tree.txt" "$run/tree-$side.txt"
        rm -f "$dir/.tree.json"
        echo "{\"side\":\"$side\",\"run\":$result,\"tree\":$tree}"
        return
    fi
    if [[ $side == native ]]; then dir=$root/native/app; else dir=$root/share/app; fi
    rm -rf "$dir/node_modules"
    sleep "$settle"
    if [[ $side == native ]]; then
        result=$(cd "$dir" && node -e "$timer" "${npm_args[@]}" --cache "$root/cache" ${native_args[@]+"${native_args[@]}"})
    else
        result=$(docker exec "$container" node -e "$timer" "${npm_args[@]}")
    fi
    tree=$(node -e "$manifest" "$dir/node_modules" "$run/tree-${side%%:*}.txt")
    echo "{\"side\":\"$side\",\"run\":$result,\"tree\":$tree}"
}

# 5. Samples.
results=$run/samples.jsonl
: >"$results"
total=$((warmup + samples))
sides=(native)
if [[ ${#variant_names[@]} -eq 0 ]]; then
    sides+=(container)
else
    for name in "${variant_names[@]}"; do sides+=("container:$name"); done
fi
[[ -n $modules_volume ]] && sides+=(container-volume)
set_variant() { # side → runs the variant's command, if any
    local i
    for i in "${!variant_names[@]}"; do
        [[ $1 == "container:${variant_names[$i]}" ]] && guest "${variant_cmds[$i]}"
    done
    return 0
}
for round in $(seq "$total"); do
    for side in "${sides[@]}"; do
        set_variant "$side"
        line=$(sample "$side")
        if [[ $round -gt $warmup ]]; then echo "$line" >>"$results"; fi
        log "round $round/$total $side: $line"
    done
done

summary=$(node -e '
const fs = require("fs");
const rows = fs.readFileSync(process.argv[1], "utf8").trim().split("\n").map(JSON.parse);
const med = a => { const s = [...a].sort((x, y) => x - y), n = s.length;
  return n % 2 ? s[(n - 1) / 2] : (s[n / 2 - 1] + s[n / 2]) / 2; };
const out = {project: process.argv[2], lock_sha256: process.argv[3], packages: +process.argv[4],
  image: process.argv[5], versions: process.argv[6], samples: +process.argv[7],
  native_platform: process.argv[8]};
out.sides = [...new Set(rows.map(x => x.side))];
for (const side of out.sides) {
  const r = rows.filter(x => x.side === side), ms = r.map(x => x.run.ms);
  out[side] = {median_ms: Math.round(med(ms)), min_ms: Math.round(Math.min(...ms)),
    max_ms: Math.round(Math.max(...ms)), failed: r.filter(x => x.run.status !== 0).length,
    trees: [...new Set(r.map(x => x.tree.sha))].length, files: r[0].tree.files, bytes: r[0].tree.bytes};
}
out.same_tree = out.native_platform === "linux"
  ? new Set(rows.map(x => x.tree.sha)).size === 1
  : out.sides.every(s => out[s].trees === 1);
for (const s of out.sides.slice(1)) out[s].ratio = +(out[s].median_ms / out.native.median_ms).toFixed(2);
console.log(JSON.stringify(out));
' "$results" "$project" "$lock_sha" "$packages" "$image" "$host_versions" "$samples" "$platform")
echo "$summary"
if [[ -n $out ]]; then
    node -e 'const fs = require("fs");
fs.writeFileSync(process.argv[1], JSON.stringify({summary: JSON.parse(process.argv[2]),
  samples: fs.readFileSync(process.argv[3], "utf8").trim().split("\n").map(JSON.parse)}, null, 1) + "\n");' \
        "$out" "$summary" "$results"
fi
for side in "${sides[@]:1}"; do
    [[ -n $trace ]] || break
    [[ $side == container-volume ]] && continue
    file=$trace
    [[ $side == container ]] || file=$trace.${side#container:}
    set_variant "$side"
    log "traced container run ($side)"
    rm -rf "$root/share/app/node_modules"
    mkdir -p "$root/share/trace"
    sleep "$settle"
    docker run --rm --privileged --network none -v "$root/share/app:/app" \
        -v "$root/share/trace:/trace" -v "$volume:/root/.npm" -w /app "$image" sh -ec '
        t=/sys/kernel/tracing
        [ -e $t/trace ] || mount -t tracefs nodev $t
        echo 0 >$t/tracing_on; echo 32768 >$t/buffer_size_kb; : >$t/trace
        echo 1 >$t/events/fuse/fuse_request_send/enable
        echo 1 >$t/events/fuse/fuse_request_end/enable
        echo 1 >$t/tracing_on
        "$@"
        echo 0 >$t/tracing_on
        cat $t/trace >/trace/trace.txt' sh npm "${npm_args[@]}"
    mv "$root/share/trace/trace.txt" "$file"
    node bench/fuse-trace.js "$file" >&2
done
if ! grep -q '"same_tree":true' <<<"$summary"; then
    echo "the trees differ between samples or sides; last native vs. container sample:" >&2
    diff "$run/tree-native.txt" "$run/tree-container.txt" | head -20 >&2
    exit 1
fi
