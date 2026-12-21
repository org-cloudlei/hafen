#!/usr/bin/env bash
# A/B of the published-port forwarder on localhost (#79): `hafend --forward-threads` 0 (the
# default, copying on the daemon's main thread) against N, through the full path
# 127.0.0.1:<port> → hafend → guest IP → DNAT → container. With --offload the candidate is
# `hafend --forward-offload N` instead (the forward_threads column then holds that N); the
# offload tunables (HAFEN_FORWARD_ENGINE, *_CHUNK_KIB, *_CHUNKS, *_OFFLOAD_AFTER_KIB) in the
# environment then apply to the candidate only, as the inline side does not read them.
#
#   bench/forward-ab.sh --image-tar FILE [--threads N] [--offload] [--base-hafend PATH]
#       [--napi-threaded] [--guest-stats] [--floor GBIT] [--boots N] [--samples N] [--seconds N]
#       [HAFEND]
#
# --threads 0 keeps the candidate on the default copy, for an A/B of two builds
# (--base-hafend: the base side's daemon, e.g. a build of main; HAFEND is the candidate's) or of
# the guest setting below. --napi-threaded: candidate boots start their daemon with
# HAFEN_EXPERIMENTAL_THREADED_NAPI=1, base boots with 0 (hafend --experimental-threaded-napi:
# the guest boots with hafen.uplink_napi=threaded and hafen-init switches its uplink to threaded
# NAPI, so the uplink's receive processing runs in kernel threads the scheduler places instead of
# softirq on the vCPU that takes the interrupt; network.md). Each boot is a fresh VM, so nothing
# persists. The switch is checked on every boot, before and after the samples: the uplink (the
# guest's default route) must read threaded = 1 on candidate boots and 0 on base boots, and
# hafen-init must have logged enabling it on candidate boots only (console log). Otherwise the run
# stops: a rootfs or daemon without the switch would make the two sides the same.
# --guest-stats (implied by --napi-threaded): extra columns from the guest between the samples'
# start and end, per vCPU (a/b, vCPU 0/1): NET_RX softirqs, busy % and softirq % of each vCPU,
# to see where receive processing ran and what it cost. Two short containers on the guest's host
# network read them (/proc/softirqs, /proc/stat, /proc/net/route and /sys/class/net, read-only,
# no privileges) before and after the samples, outside the timed transfers.
# --floor (default 40): the upload rate whose undershoots are counted per boot and per side.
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
# its phys_footprint after them. Prints one TSV line per boot, then per side the median of the boot
# medians, the slowest upload sample and the samples below the floor, and a verdict
# (bench/forward-ab-report.py) to stdout; progress goes to stderr. Results: network.md,
# "Published ports on localhost (#79)".
set -euo pipefail

threads=2 boots=3 samples=3 seconds=2 image_tar= hafend=target/release/hafend base_hafend=
napi_threaded=0 guest_stats=0 floor=40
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
        --base-hafend) base_hafend=$2; shift 2 ;;
        --napi-threaded) napi_threaded=1; shift ;;
        --guest-stats) guest_stats=1; shift ;;
        --floor) floor=$2; shift 2 ;;
        -h|--help) sed -n '2,47p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) hafend=$1; shift ;;
    esac
done
[[ -n $image_tar && -f $image_tar ]] || { echo "--image-tar FILE is required" >&2; exit 2; }
[[ $threads -ge 2 || $threads -eq 0 ]] || { echo "--threads must be 0 or at least 2" >&2; exit 2; }
if [[ $threads -eq 0 && -z $base_hafend && $napi_threaded -eq 0 ]]; then
    echo "--threads 0 compares nothing without --base-hafend or --napi-threaded" >&2
    exit 2
fi
((napi_threaded)) && guest_stats=1

cd "$(dirname "$0")/.."
report=(python3 -I bench/forward-ab-report.py)
base_hafend=${base_hafend:-$hafend}
for daemon in "$hafend" "$base_hafend"; do
    [[ -x $daemon ]] || { echo "no executable $daemon (cargo xtask sign --release)" >&2; exit 2; }
done

work=$(mktemp -d /tmp/hafen-fwd.XXXXXX) # short: socket paths are limited to 104 bytes
pid=
client=() # docker with the current boot's private socket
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

# What forward-ab-report.py reads from the guest: the uplink (the default route's device), its
# threaded NAPI setting, NET_RX softirqs per vCPU and the per-vCPU lines of /proc/stat. Runs in
# a container on the guest's host network, so /proc/net/route and /sys/class/net are the guest's.
read -r -d '' probe_script <<'EOF' || true
dev=$(awk '$2 == "00000000" { print $1; exit }' /proc/net/route)
echo "uplink $dev"
echo "threaded $(cat "/sys/class/net/$dev/threaded" 2>/dev/null || echo missing)"
awk '$1 == "NET_RX:" { $1 = "softirq NET_RX:"; print }' /proc/softirqs
grep '^cpu[0-9]' /proc/stat
EOF
probe() { # probe <file>
    "${client[@]}" run --rm --network host "$image" sh -c "$probe_script" >"$1"
}

# boot <side> <threads> <index>: one disposable daemon, one measurement.
boot() {
    local side=$1 forward=$2 index=$3 dir=$work/$3 daemon=$hafend
    mkdir -p "$dir"
    # Explicit for both sides, so neither inherits a copy mode from the environment.
    local -a mode=(HAFEN_FORWARD_THREADS=0 HAFEN_FORWARD_OFFLOAD=0 HAFEN_EXPERIMENTAL_THREADED_NAPI=0)
    local expect=any # the uplink's threaded value this boot must show
    if [[ $side == candidate ]]; then
        [[ $forward -eq 0 ]] || mode+=("$candidate=$forward")
        if ((napi_threaded)); then mode+=(HAFEN_EXPERIMENTAL_THREADED_NAPI=1); expect=1; fi
    else
        daemon=$base_hafend
        if ((napi_threaded)); then expect=0; fi
    fi
    env "${mode[@]}" HAFEN_LOG="${HAFEN_LOG:-info}" env -u MallocNanoZone "$daemon" \
        --socket "$dir/g.sock" --docker-socket "$dir/d.sock" \
        --containers-dir "$dir/containers" --state "$dir/state/hafen.db" \
        --console-log "$dir/console.log" --mac-file "$work/mac-address" \
        --kernel "${HAFEN_KERNEL:-target/kernel/Image}" --rootfs "${HAFEN_ROOTFS:-target/rootfs/rootfs.erofs}" \
        --data-template "${HAFEN_DATA_TEMPLATE:-target/rootfs/data.ext4}" \
        --data-disk "$work/data.img" --no-share >"$dir/hafend.log" 2>&1 &
    pid=$!
    client=(docker --host "unix://$dir/d.sock")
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
    local before after footprint guest=$'-\t-\t-\t-\t-\t-\t-'
    if ((guest_stats)); then
        probe "$dir/probe-before.txt"
        "${report[@]}" check --expect "$expect" "$dir/probe-before.txt" "$dir/console.log" || exit 1
    fi
    before=$(cpu_ms)
    python3 -I bench/container-net.py 127.0.0.1 --samples "$samples" --seconds "$seconds" >"$dir/net.txt"
    after=$(cpu_ms)
    if ((guest_stats)); then
        probe "$dir/probe-after.txt"
        "${report[@]}" check --expect "$expect" "$dir/probe-after.txt" || exit 1
        guest=$("${report[@]}" boot --floor "$floor" "$dir/net.txt" "$dir/probe-before.txt" "$dir/probe-after.txt")
    fi
    footprint=$(footprint --format bytes --noCategories "$pid" | awk '/phys_footprint:/ { print $2; exit }')
    "${client[@]}" rm -f netbench >/dev/null
    stop_daemon
    # The last line of container-net.py: "median <upload> <download>".
    read -r _ up down < <(tail -1 "$dir/net.txt")
    printf '%s\t%s\t%s\t%s\t%s\t%d\t%d\t%s\n' "$side" "$forward" "$index" "$up" "$down" \
        $((after - before)) $((footprint / 1024)) "$guest" | tee -a "$work/results.tsv"
    cat "$dir/net.txt" >&2
}

header='side\tforward_threads\tboot\tupload_gbit\tdownload_gbit\thafend_cpu_ms\tphys_footprint_kib'
header+='\tupload_min_gbit\tupload_below_floor\tuplink\tthreaded\tguest_net_rx\tguest_busy_pct\tguest_softirq_pct'
printf '%b\n' "$header" | tee "$work/results.tsv"
index=0
for round in $(seq "$boots"); do
    if ((round % 2)); then order=(base candidate); else order=(candidate base); fi
    for side in "${order[@]}"; do
        index=$((index + 1))
        echo "boot $index: $side" >&2
        if [[ $side == base ]]; then boot base 0 "$index"; else boot candidate "$threads" "$index"; fi
    done
done

"${report[@]}" summary --floor "$floor" "$work/results.tsv" "$work"
