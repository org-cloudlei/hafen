#!/usr/bin/env bash
# A/B of the published-port forwarder on localhost (#79): `hafend --forward-threads` 0 (the
# default, copying on the daemon's main thread) against N, through the full path
# 127.0.0.1:<port> → hafend → guest IP → DNAT → container. With --offload the candidate is
# `hafend --forward-offload N` instead (the forward_threads column then holds that N); the
# offload tunables (HAFEN_FORWARD_ENGINE, *_CHUNK_KIB, *_CHUNKS, *_OFFLOAD_AFTER_KIB) in the
# environment then apply to the candidate only, as the inline side does not read them.
#
#   bench/forward-ab.sh --image-tar FILE [--threads N] [--offload] [--boots N] [--samples N] [--seconds N] [HAFEND]
#
# FILE is `docker save` of an arm64 Alpine image with socat, tagged h142bench:local (network.md,
# "Reproduce the container variant"). HAFEND defaults to target/release/hafend (sign it first with
# `cargo xtask sign --release`). Each boot is a disposable daemon on private sockets, state and
# containers directory, console log and MAC file, with a scratch data disk cloned from the
# template (target/rootfs/data.ext4 or HAFEN_DATA_TEMPLATE) and shared by the boots of this run only.
# Every Docker command uses an explicit private socket and an empty Docker configuration.
# Boots alternate ABBA (--boots per side, default 3). Per boot:
# `bench/container-net.py 127.0.0.1` (one stream each way, 1 MiB buffers, --samples after a
# warm-up pair, --seconds each), hafend's CPU time during all samples (warm-up included) and
# its phys_footprint after them. Prints one TSV line per boot and the median of the boot medians
# per side to stdout; progress goes to stderr. Results: network.md, "Published ports on localhost (#79)".
set -euo pipefail

threads=2 boots=3 samples=3 seconds=2 image_tar= hafend=target/release/hafend
candidate=HAFEN_FORWARD_THREADS # the variable that gets the candidate's N
image=h142bench:local
while [[ $# -gt 0 ]]; do
    case $1 in
        --threads) threads=$2; shift 2 ;;
        --boots) boots=$2; shift 2 ;;
        --samples) samples=$2; shift 2 ;;
        --seconds) seconds=$2; shift 2 ;;
        --image-tar) image_tar=$2; shift 2 ;;
        --offload) candidate=HAFEN_FORWARD_OFFLOAD; shift ;;
        -h|--help) sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) hafend=$1; shift ;;
    esac
done
[[ -n $image_tar && -f $image_tar ]] || { echo "--image-tar FILE is required" >&2; exit 2; }
[[ $threads -ge 2 ]] || { echo "--threads must be at least 2" >&2; exit 2; }

cd "$(dirname "$0")/.."
[[ -x $hafend ]] || { echo "no executable $hafend (cargo xtask sign --release)" >&2; exit 2; }

work=$(mktemp -d /tmp/hafen-fwd.XXXXXX) # short: socket paths are limited to 104 bytes
pid=
stop_daemon() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null && wait "$pid" 2>/dev/null || true
        pid=
    fi
}
cleanup() {
    stop_daemon
    rm -rf "$work"
}
trap cleanup EXIT

# DOCKER_CONTEXT can override DOCKER_HOST. Never run cleanup on a configured engine.
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_TLS DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_API_VERSION
export DOCKER_CONFIG="$work/docker-config"
mkdir "$DOCKER_CONFIG"

cpu_ms() { # user + system time of $pid in ms, from `ps -o time=` ([[hh:]mm:]ss.cc)
    ps -o time= -p "$pid" | awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; printf "%d", s * 1000 }'
}

# Waits until the source port serves data, i.e. socat in the container listens.
wait_for_source() {
    for _ in $(seq 300); do
        if python3 -I -c 'import socket,sys
s = socket.create_connection(("127.0.0.1", 15002), 1)
s.settimeout(1)
sys.exit(0 if s.recv(1) else 1)' 2>/dev/null; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

# boot <side> <threads> <index>: one disposable daemon, one measurement.
boot() {
    local side=$1 forward=$2 index=$3 dir=$work/$3
    mkdir -p "$dir"
    # Explicit for both sides, so neither inherits a copy mode from the environment.
    local -a mode=(HAFEN_FORWARD_THREADS=0 HAFEN_FORWARD_OFFLOAD=0)
    if [[ $side == candidate ]]; then mode+=("$candidate=$forward"); fi
    env "${mode[@]}" HAFEN_LOG="${HAFEN_LOG:-info}" env -u MallocNanoZone "$hafend" \
        --socket "$dir/g.sock" --docker-socket "$dir/d.sock" \
        --containers-dir "$dir/containers" --state "$dir/state/hafen.db" \
        --console-log "$dir/console.log" --mac-file "$work/mac-address" \
        --kernel "${HAFEN_KERNEL:-target/kernel/Image}" --rootfs "${HAFEN_ROOTFS:-target/rootfs/rootfs.erofs}" \
        --data-template "${HAFEN_DATA_TEMPLATE:-target/rootfs/data.ext4}" \
        --data-disk "$work/data.img" --no-share >"$dir/hafend.log" 2>&1 &
    pid=$!
    local -a client=(docker --host "unix://$dir/d.sock")
    for attempt in $(seq 600); do
        "${client[@]}" info >/dev/null 2>&1 && break
        kill -0 "$pid" 2>/dev/null || { cat "$dir/hafend.log" >&2; exit 1; }
        if [[ $attempt -eq 600 ]]; then
            echo "private hafend failed to become ready" >&2
            exit 1
        fi
        sleep 0.1
    done
    "${client[@]}" image inspect "$image" >/dev/null 2>&1 || "${client[@]}" load -q -i "$image_tar" >&2
    "${client[@]}" run -d --name netbench -p 127.0.0.1:15001:15001 -p 127.0.0.1:15002:15002 "$image" sh -c '
        socat -u -b 1048576 TCP-LISTEN:15001,reuseaddr,fork OPEN:/dev/null &
        exec socat -u -b 1048576 OPEN:/dev/zero TCP-LISTEN:15002,reuseaddr,fork' >/dev/null
    wait_for_source || { echo "the container's source port did not come up" >&2; exit 1; }
    local before after footprint
    before=$(cpu_ms)
    python3 -I bench/container-net.py 127.0.0.1 --samples "$samples" --seconds "$seconds" >"$dir/net.txt"
    after=$(cpu_ms)
    footprint=$(footprint --format bytes --noCategories "$pid" | awk '/phys_footprint:/ { print $2; exit }')
    "${client[@]}" rm -f netbench >/dev/null
    stop_daemon
    # The last line of container-net.py: "median <upload> <download>".
    read -r _ up down < <(tail -1 "$dir/net.txt")
    printf '%s\t%s\t%s\t%s\t%s\t%d\t%d\n' "$side" "$forward" "$index" "$up" "$down" \
        $((after - before)) $((footprint / 1024)) | tee -a "$work/results.tsv"
    cat "$dir/net.txt" >&2
}

printf 'side\tforward_threads\tboot\tupload_gbit\tdownload_gbit\thafend_cpu_ms\tphys_footprint_kib\n'
index=0
for round in $(seq "$boots"); do
    if ((round % 2)); then order=(base candidate); else order=(candidate base); fi
    for side in "${order[@]}"; do
        index=$((index + 1))
        echo "boot $index: $side" >&2
        if [[ $side == base ]]; then boot base 0 "$index"; else boot candidate "$threads" "$index"; fi
    done
done

python3 -I - "$work/results.tsv" <<'EOF'
import statistics, sys
rows = [line.split("\t") for line in open(sys.argv[1]) if line.strip()]
for side in ("base", "candidate"):
    mine = [r for r in rows if r[0] == side]
    up = statistics.median(float(r[3]) for r in mine)
    down = statistics.median(float(r[4]) for r in mine)
    print(f"# {side}: median of {len(mine)} boot medians: upload {up:.2f}, download {down:.2f} Gbit/s")
EOF
