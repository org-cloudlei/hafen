#!/usr/bin/env bash
# Linux half of the file server spike (RFC 0001, issue #43): a real offline `npm ci` and a 1 GiB
# sequential read, natively and through the experimental FUSE server (crates/hafen-fuse) mounted
# with the Linux kernel's own FUSE client, per server profile. Request counts per opcode come
# from the server. LINUX RESULTS ONLY: no VM, no vsock, no Apple server. What carries over to the
# Mac is the number of synchronous requests per file, not the times (bench/fs.md).
#
#   bench/fuse-linux.sh [options]
#
#   --node DIR        directory with node and npm (default: the ones on PATH)
#   --rev REV         git revision whose docs/package*.json are installed (default c9f7d96)
#   --profiles LIST   server profiles, space separated (default "apple lean notified"); any
#                     name of `Profile::named`, such as lean+relay or validated+names+relay
#   --relay           also measure each profile through the stream relay (the vsock path)
#   --direct-off      skip the sides that serve /dev/fuse directly (with --relay: relay only)
#   --baseline BIN    A/B: also run every FUSE side with this build of the `mount` example
#                     (sides `base-fuse:P`, `base-relay:P`), alternating with this tree's build
#                     in every round
#   -n N              measured rounds (default 10)
#   --warmup N        unmeasured rounds before them (default 1)
#   --read-mib N      size of the sequential read file in MiB (default 1024; 0 skips it)
#   --out FILE        samples and summary as JSON
#   --keep            keep the scratch directory
#
# Needs unprivileged user namespaces (`unshare -rm`) and /dev/fuse. Every side runs as root in
# a user namespace, so npm behaves the same everywhere. Each round: per side, remove
# node_modules natively (untimed), then time `npm ci --offline` with the same Node timer as
# bench/npm-install.sh. After every sample the tree is listed with modes, sizes, link targets and
# SHA-256 of every file's contents; all sides must produce the same tree.
set -euo pipefail

cd "$(dirname "$0")/.."
node_dir=
rev=c9f7d96
profiles="apple lean notified"
relay=
direct=1
baseline=
samples=10
warmup=1
read_mib=1024
out=
keep=
while [[ $# -gt 0 ]]; do
    case $1 in
        --node) node_dir=$2; shift 2 ;;
        --rev) rev=$2; shift 2 ;;
        --profiles) profiles=$2; shift 2 ;;
        --relay) relay=1; shift ;;
        --direct-off) direct=; shift ;;
        --baseline) baseline=$(realpath -m -- "$2"); shift 2 ;;
        -n) samples=$2; shift 2 ;;
        --warmup) warmup=$2; shift 2 ;;
        --read-mib) read_mib=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --keep) keep=1; shift ;;
        -h|--help) sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
# Checked before anything is built or fetched.
mounter=$PWD/target/release/examples/mount
same_build() { [[ $baseline == "$(realpath -m -- "$mounter")" || $baseline -ef $mounter ]]; }
[[ -n $direct || -n $relay ]] || { echo "--direct-off needs --relay" >&2; exit 2; }
if [[ -n $baseline ]]; then
    [[ -f $baseline && -x $baseline ]] || { echo "--baseline: $baseline is not executable" >&2; exit 2; }
    ! same_build || { echo "--baseline: $baseline is the build under test; copy the old build elsewhere" >&2; exit 2; }
fi
[[ -n $node_dir ]] && export PATH=$node_dir:$PATH
command -v node >/dev/null || { echo "needs node and npm" >&2; exit 2; }
unshare --user --map-root-user --mount true || { echo "needs unshare -rm" >&2; exit 2; }
log() { echo "[$(date +%H:%M:%S)] $*" >&2; }

log "building the server (release)"
cargo build --quiet --release -p hafen-fuse --example mount
if [[ -n $baseline ]] && same_build; then
    echo "--baseline: $baseline is the build under test" >&2
    exit 2
fi

root=$(mktemp -d "${TMPDIR:-/tmp}/hafen-fuse-bench.XXXXXX")
cleanup() { if [[ -z $keep ]]; then rm -rf "$root"; else log "kept $root"; fi; }
trap cleanup EXIT
mkdir -p "$root/native/app" "$root/share/app" "$root/mnt" "$root/stats"
for f in package.json package-lock.json .npmrc; do
    if git cat-file -e "$rev:docs/$f" 2>/dev/null; then
        git show "$rev:docs/$f" >"$root/native/app/$f"
        cp "$root/native/app/$f" "$root/share/app/$f"
    fi
done
lock_sha=$(sha256sum "$root/native/app/package-lock.json" | cut -d' ' -f1)
versions="$(node -v) $(npm -v)"
log "lock $lock_sha, node/npm $versions, kernel $(uname -r)"

timer='const {spawnSync} = require("child_process");
const t0 = process.hrtime.bigint();
const r = spawnSync("npm", process.argv.slice(1), {stdio: ["ignore", "ignore", "inherit"]});
console.log(JSON.stringify({ms: Number(process.hrtime.bigint() - t0) / 1e6, status: r.status}));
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
npm_args=(ci --offline --ignore-scripts --no-audit --no-fund --no-update-notifier --loglevel=error
    --cache "$root/cache")
in_ns() { unshare --user --map-root-user --mount --propagation private "$@"; }

log "warming the npm cache (online, untimed)"
(cd "$root/native/app" && in_ns npm ci --ignore-scripts --no-audit --no-fund --no-update-notifier \
    --loglevel=error --cache "$root/cache" >/dev/null)
rm -rf "$root/native/app/node_modules"

sides=(native)
for p in $profiles; do
    for kind in ${direct:+fuse} ${relay:+relay}; do
        [[ -n $baseline ]] && sides+=("base-$kind:$p")
        sides+=("$kind:$p")
    done
done
results=$root/samples.jsonl
: >"$results"
sample() { # side round → one JSON line
    local side=$1 dir kind profile result tree stats=
    kind=${side%%:*}
    profile=${side#*:}
    local bin=$mounter
    if [[ $kind == base-* ]]; then bin=$baseline; kind=${kind#base-}; fi
    if [[ $kind == native ]]; then dir=$root/native/app; else dir=$root/share/app; fi
    rm -rf "$dir/node_modules"
    if [[ $kind == native ]]; then
        result=$(cd "$dir" && in_ns node -e "$timer" "${npm_args[@]}")
    else
        local extra=()
        [[ $kind == relay ]] && extra=(--relay)
        stats=$root/stats/$side.json
        result=$(in_ns "$bin" --profile "$profile" "${extra[@]}" --stats "$stats" \
            "$root/share" "$root/mnt" -- sh -c 'cd "$1" && shift && exec node -e "$@"' sh \
            "$root/mnt/app" "$timer" "${npm_args[@]}")
    fi
    tree=$(node -e "$manifest" "$dir/node_modules" "$root/tree-${side//:/-}.txt")
    if [[ -n $stats ]]; then
        echo "{\"side\":\"$side\",\"run\":$result,\"tree\":$tree,\"requests\":$(cat "$stats")}"
    else
        echo "{\"side\":\"$side\",\"run\":$result,\"tree\":$tree}"
    fi
}
total=$((warmup + samples))
for round in $(seq "$total"); do
    for side in "${sides[@]}"; do
        line=$(sample "$side")
        [[ $round -gt $warmup ]] && echo "$line" >>"$results"
        log "round $round/$total $side: $(cut -c1-160 <<<"$line")"
    done
done

reads=$root/reads.jsonl
: >"$reads"
if [[ $read_mib -gt 0 ]]; then
    # A fresh file per sample, written natively (so it is in the host's page cache), read once
    # in 1 MiB blocks: natively, or through the mount.
    read_once() { # path → MB/s
        local t0 t1
        t0=$(date +%s%N)
        dd if="$1" of=/dev/null bs=1M status=none
        t1=$(date +%s%N)
        node -e 'const [mib, t1, t0] = process.argv.slice(1).map(Number);
console.log((mib * 1048576 / ((t1 - t0) / 1e9) / 1e6).toFixed(0))' "$read_mib" "$t1" "$t0"
    }
    export -f read_once
    export read_mib
    for round in $(seq "$total"); do
        for side in "${sides[@]}"; do
            rm -f "$root/share/big"
            head -c $((read_mib * 1048576)) /dev/urandom >"$root/share/big"
            kind=${side%%:*}
            profile=${side#*:}
            bin=$mounter
            if [[ $kind == base-* ]]; then bin=$baseline; kind=${kind#base-}; fi
            if [[ $kind == native ]]; then
                mbs=$(read_once "$root/share/big")
            else
                extra=()
                [[ $kind == relay ]] && extra=(--relay)
                mbs=$(in_ns "$bin" --profile "$profile" "${extra[@]}" --stats /dev/null \
                    "$root/share" "$root/mnt" -- bash -c 'read_once "$1"' sh "$root/mnt/big")
            fi
            [[ $round -gt $warmup ]] && echo "{\"side\":\"$side\",\"mb_s\":$mbs}" >>"$reads"
            log "read round $round/$total $side: $mbs MB/s"
        done
    done
    rm -f "$root/share/big"
fi

summary=$(node -e '
const fs = require("fs");
const rows = fs.readFileSync(process.argv[1], "utf8").trim().split("\n").map(JSON.parse);
const reads = fs.readFileSync(process.argv[2], "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
const med = a => { const s = [...a].sort((x, y) => x - y), n = s.length;
  return n % 2 ? s[(n - 1) / 2] : (s[n / 2 - 1] + s[n / 2]) / 2; };
const out = {platform: "linux", kernel: process.argv[3], lock_sha256: process.argv[4],
  versions: process.argv[5], samples: +process.argv[6], sides: [...new Set(rows.map(x => x.side))]};
const background = new Set(["FORGET", "BATCH_FORGET", "RELEASE", "RELEASEDIR", "INIT", "DESTROY", "INTERRUPT"]);
for (const side of out.sides) {
  const r = rows.filter(x => x.side === side), ms = r.map(x => x.run.ms);
  const s = {median_ms: Math.round(med(ms)), min_ms: Math.round(Math.min(...ms)),
    max_ms: Math.round(Math.max(...ms)), failed: r.filter(x => x.run.status !== 0).length,
    trees: [...new Set(r.map(x => x.tree.sha))].length, files: r[0].tree.files};
  if (r[0].requests) {
    const ops = {};
    for (const x of r) for (const [op, v] of Object.entries(x.requests)) ops[op] = (ops[op] || 0) + v.count / r.length;
    // RELAY_*: answered by the relay itself (`+relay` profiles); they never reached the server.
    let sync = 0, local = 0;
    for (const [op, n] of Object.entries(ops)) {
      if (op.startsWith("RELAY_")) local += n; else if (!background.has(op)) sync += n;
    }
    s.requests_per_sample = Object.fromEntries(Object.entries(ops).map(([k, v]) => [k, Math.round(v)]));
    s.sync_requests_per_file = +(sync / s.files).toFixed(2);
    if (local) s.relay_answers_per_file = +(local / s.files).toFixed(2);
  }
  const rd = reads.filter(x => x.side === side).map(x => x.mb_s);
  if (rd.length) s.read_mb_s = {median: med(rd), min: Math.min(...rd), max: Math.max(...rd)};
  out[side] = s;
}
for (const s of out.sides.slice(1)) out[s].ratio = +(out[s].median_ms / out.native.median_ms).toFixed(2);
out.same_tree = new Set(rows.map(x => x.tree.sha)).size === 1;
console.log(JSON.stringify(out));
' "$results" "$reads" "$(uname -r)" "$lock_sha" "$versions" "$samples")
echo "$summary"
if [[ -n $out ]]; then
    node -e 'const fs = require("fs");
fs.writeFileSync(process.argv[1], JSON.stringify({summary: JSON.parse(process.argv[2]),
  samples: fs.readFileSync(process.argv[3], "utf8").trim().split("\n").map(JSON.parse),
  reads: fs.readFileSync(process.argv[4], "utf8").trim().split("\n").filter(Boolean).map(JSON.parse)}, null, 1) + "\n");' \
        "$out" "$summary" "$results" "$reads"
fi
if ! grep -q '"same_tree":true' <<<"$summary"; then
    echo "the trees differ between samples or sides:" >&2
    for side in "${sides[@]:1}"; do
        diff "$root/tree-native.txt" "$root/tree-${side//:/-}.txt" | head -10 >&2 || true
    done
    exit 1
fi
