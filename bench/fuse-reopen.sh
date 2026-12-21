#!/usr/bin/env bash
# Reopen benchmark for `validated+backing` FUSE shares under a memory limit (issue #43): two
# builds of the `reopen` example (crates/hafen-fuse/examples/reopen.rs) read the same files
# several times each, interleaved, every run in its own memory cgroup. LINUX RESULTS ONLY: the
# backing is a local tmpfs directory, not Apple's virtiofs server; the transport a Unix socket,
# not vsock; the memory limit a cgroup, not a VM. What carries over to the Mac is how much of a
# file stays cached across opens, the `READ`s a reopen sends and the memory used, not the times.
#
#   bench/fuse-reopen.sh --base BIN --candidate BIN [options]
#
#   --base BIN        `reopen` example of the unchanged build
#   --candidate BIN   `reopen` example of the changed build
#   --memory LIMIT    cgroup memory limit per run, systemd syntax (default 768M); the stand-in
#                     for the page cache a 1 GiB VM leaves
#   --sizes LIST      file sizes in MiB, space separated (default "64 256 1024")
#   --passes N        reads per file and run: the first starts cold, the others reopen
#                     (default 4)
#   -n N              rounds; each runs both builds, the order alternating (default 5)
#   --lock FILE       hold `flock FILE` while measuring (shared with other heavy benchmarks)
#   --out FILE        one JSON line per pass, then the summary (default: stdout only)
#   --keep            keep the scratch directory with the files
#
# Needs unprivileged user namespaces (`unshare -rm`), /dev/fuse and `systemd-run --user`
# with the memory controller delegated. The files are random, written to a tmpfs directory
# before any limited run (their pages are not charged to it). Every pass hashes what it read and
# compares it with the host file (see the example); a mismatch fails the run.
set -euo pipefail

base=
candidate=
memory=768M
sizes="64 256 1024"
passes=4
rounds=5
lock=
out=
keep=
while [[ $# -gt 0 ]]; do
    case $1 in
        --base) base=$(realpath -- "$2"); shift 2 ;;
        --candidate) candidate=$(realpath -- "$2"); shift 2 ;;
        --memory) memory=$2; shift 2 ;;
        --sizes) sizes=$2; shift 2 ;;
        --passes) passes=$2; shift 2 ;;
        -n) rounds=$2; shift 2 ;;
        --lock) lock=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --keep) keep=1; shift ;;
        -h|--help) sed -n '2,27p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
[[ -x $base && -x $candidate ]] || { echo "--base and --candidate must be executables" >&2; exit 2; }

scratch=$(mktemp -d /tmp/hafen-reopen.XXXXXX)
cleanup() { [[ -n $keep ]] && echo "kept $scratch" >&2 || rm -rf -- "$scratch"; }
trap cleanup EXIT
mkdir -p "$scratch/share" "$scratch/mnt"
files=()
for mib in $sizes; do
    head -c "$((mib << 20))" /dev/urandom >"$scratch/share/f$mib"
    files+=("f$mib")
done
samples="$scratch/samples.jsonl"
: >"$samples"

if [[ -n $lock ]]; then
    exec 9>"$lock"
    flock 9
fi

run() { # build-name binary round: one cgroup per file, so its peak is the file's alone
    local file
    for file in "${files[@]}"; do
        systemd-run --user --scope --quiet -p MemoryMax="$memory" -p MemorySwapMax=0 \
            unshare --user --map-root-user --mount --propagation private \
            "$2" --passes "$passes" "$scratch/share" "$scratch/mnt" "$file" |
            sed "s/^{/{\"build\":\"$1\",\"round\":$3,\"memory\":\"$memory\",/" >>"$samples"
    done
}

for ((round = 1; round <= rounds; round++)); do
    if ((round % 2)); then
        run base "$base" "$round"
        run candidate "$candidate" "$round"
    else
        run candidate "$candidate" "$round"
        run base "$base" "$round"
    fi
    echo "round $round of $rounds done" >&2
done

summary=$(python3 -I - "$samples" <<'EOF'
import json, statistics, sys
rows = [json.loads(line) for line in open(sys.argv[1])]
assert rows and all(r["hash_ok"] for r in rows), "a pass read other bytes than the host's"
out = {"memory": rows[0]["memory"], "rounds": max(r["round"] for r in rows), "files": {}}
for name in dict.fromkeys(r["file"] for r in rows):
    entry = out["files"].setdefault(name, {"size": rows[0]["size"]})
    for build in ("base", "candidate"):
        mine = [r for r in rows if r["file"] == name and r["build"] == build]
        entry["size"] = mine[0]["size"]
        def med(key, first):
            return statistics.median(r[key] for r in mine if (r["pass"] == 1) == first)
        entry[build] = {
            "first_gbps": med("gbps", True),
            "reopen_gbps": med("gbps", False),
            "reopen_read_requests": med("read_requests", False),
            "reopen_cached_mib_at_open": med("cached_at_open", False) / 2**20,
            "peak_mib": statistics.median(r["cgroup_peak"] for r in mine) / 2**20,
            "reopen_samples": sum(1 for r in mine if r["pass"] > 1),
        }
    b, c = entry["base"], entry["candidate"]
    entry["reopen_candidate_over_base"] = c["reopen_gbps"] / b["reopen_gbps"]
print(json.dumps(out, indent=1))
EOF
)
if [[ -n $out ]]; then
    { cat "$samples"; echo "$summary"; } >"$out"
fi
echo "$summary"
