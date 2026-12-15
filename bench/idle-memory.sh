#!/usr/bin/env bash
# Idle memory and CPU of hafend (SLO "Daemon RAM", PLAN.md chapter 4; issue #100).
#
#   bench/idle-memory.sh [--no-vm] [--idle SECONDS] [HAFEND]
#
# Starts HAFEND (default target/release/hafend; sign it first with `cargo xtask sign --release`)
# on a private socket, waits until `hafen status` reports the VM as running (or the API, with
# --no-vm), lets it idle for SECONDS (default 60) and then reports, for the idle process:
#
#   phys_footprint  dirty + compressed memory owned by the process (`footprint`; what Activity
#                   Monitor shows as "Memory" and what jetsam acts on)
#   rss             resident pages (`ps`), which also counts clean, shared pages of system
#                   frameworks (Foundation, Virtualization, …) that every process maps
#   cpu_ms          CPU time used during the idle period (`ps`, 10 ms resolution; the 0 % idle
#                   CPU SLO)
#   wakeups         idle wakeups during the idle period (`top`; the SLO allows at most 1/s)
#   threads         thread count at the end
#   boot_ms         VM boot time as logged by hafend (create + start until hafen-init answers)
#
# The VM boots from ~/.hafen/vm/{Image,rootfs.erofs} (`cargo xtask install-vm`) unless
# HAFEN_KERNEL / HAFEN_ROOTFS point elsewhere. The guest console goes to a temporary file, and
# the data disk is a fresh clone (64 GiB, sparse) of ~/.hafen/vm/data.ext4 (or
# HAFEN_DATA_TEMPLATE) in the same temporary directory, never the user's data.img.
# hafend sets MallocSpaceEfficient=1 itself (crates/hafend/src/main.rs); run with
# MallocSpaceEfficient=0 to measure without it. MallocNanoZone is removed from the environment so
# a value inherited from a terminal or IDE does not change the result.
# Prints one line of JSON to stdout; progress goes to stderr. Results: bench/memory.md.
set -euo pipefail

idle=60
no_vm=()
hafend=target/release/hafend
while [[ $# -gt 0 ]]; do
    case $1 in
        --no-vm) no_vm=(--no-vm); shift ;;
        --idle) idle=$2; shift 2 ;;
        -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) hafend=$1; shift ;;
    esac
done

cd "$(dirname "$0")/.."
[[ -x $hafend ]] || { echo "no executable $hafend (cargo xtask sign --release)" >&2; exit 2; }
cargo build --quiet --package hafen-cli
hafen=target/debug/hafen

work=$(mktemp -d /tmp/hafen-idle.XXXXXX) # short: socket paths are limited to 104 bytes
socket=$work/hafend.sock
# A private state database: never the user's containers.
args=(--socket "$socket" --docker-socket "$work/docker.sock" --containers-dir "$work/containers" --state "$work/state/hafen.db" "${no_vm[@]}")
[[ ${#no_vm[@]} -eq 0 ]] && args+=(--console-log "$work/console.log" --data-disk "$work/data.img" --mac-file "$work/mac-address")
HAFEN_LOG=${HAFEN_LOG:-info} env -u MallocNanoZone "$hafend" "${args[@]}" >"$work/hafend.log" 2>&1 &
pid=$!
cleanup() {
    kill -TERM "$pid" 2>/dev/null && wait "$pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

# Wait for the daemon (and the VM) without a fixed sleep: up to 30 s.
want='"vm_state": "running"'
[[ ${#no_vm[@]} -gt 0 ]] && want='"running": true'
for _ in $(seq 300); do
    if HAFEN_SOCKET=$socket "$hafen" status --json 2>/dev/null | grep -q "$want"; then
        ready=1
        break
    fi
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
done
if [[ -z ${ready:-} ]]; then
    echo "hafend did not become ready:" >&2
    cat "$work/hafend.log" >&2
    exit 1
fi

cpu_ms() { # user + system time of $pid in ms, from `ps -o time=` ([[hh:]mm:]ss.cc)
    ps -o time= -p "$pid" | awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; printf "%d", s * 1000 }'
}
idle_wakeups() { # cumulative idle wakeups of $pid
    top -l 1 -pid "$pid" -stats idlew | tail -1 | tr -dc '0-9'
}
echo "hafend ready (pid $pid); idling for ${idle}s" >&2
before=$(cpu_ms)
wakeups_before=$(idle_wakeups)
sleep "$idle"
after=$(cpu_ms)
wakeups_after=$(idle_wakeups)

footprint_bytes=$(footprint --format bytes --noCategories "$pid" | awk '/phys_footprint:/ { print $2; exit }')
peak_bytes=$(footprint --format bytes --noCategories "$pid" | awk '/phys_footprint_peak:/ { print $2; exit }')
rss_kib=$(ps -o rss= -p "$pid" | tr -d ' ')
threads=$(($(ps -M -p "$pid" | wc -l) - 1))
boot_ms=$(sed -e $'s/\e\\[[0-9;]*m//g' "$work/hafend.log" |
    sed -n 's/.*VM running.*boot_ms=\([0-9]*\).*/\1/p' | head -1)
printf '{"binary":"%s","vm":%s,"idle_s":%s,"phys_footprint_kib":%d,"phys_footprint_peak_kib":%d,"rss_kib":%d,"cpu_ms":%d,"wakeups":%d,"threads":%d,"boot_ms":%s}\n' \
    "$hafend" "$([[ ${#no_vm[@]} -eq 0 ]] && echo true || echo false)" "$idle" \
    $((footprint_bytes / 1024)) $((peak_bytes / 1024)) "$rss_kib" $((after - before)) \
    $((wakeups_after - wakeups_before)) "$threads" "${boot_ms:-null}"
