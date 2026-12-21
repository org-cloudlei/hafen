#!/usr/bin/env bash
# Checks bench/forward-ab.sh itself, without a VM (Linux or macOS): fake `hafend`, `docker` and
# `footprint` on PATH, Python servers on 127.0.0.1:15001/15002 in place of the container's socat.
#
#   bench/forward-ab-check.sh        # KEEP=1 keeps the fake files and outputs for inspection
#
# The fake daemon plays hafen-init's part of `--napi-threaded`: with
# HAFEN_EXPERIMENTAL_THREADED_NAPI=1 it logs enabling threaded NAPI on eth0 to the console log and
# reports threaded = 1 for the guest probe. The fake `docker run --network host … sh -c SCRIPT`
# runs forward-ab.sh's real probe script on this machine, with /proc/net/route and
# /sys/class/net/ rewritten to the fake guest's files (the NET_RX and CPU lines are this
# machine's). Cases:
#
# 1. A working switch: the run completes, candidate rows show threaded 1, base rows 0, and the
#    verdict is printed.
# 2. A candidate daemon that ignores the switch (an old build or rootfs): the run stops at the
#    first candidate boot with "switch check failed".
# 3. A base boot with threaded NAPI on: the run stops at the first base boot.
# 4. The switch turned off during the samples: the check after the samples stops the run.
#
# Every case must leave no daemon or server running and remove its scratch directory. The
# throughput numbers are this machine's loopback through Python and mean nothing.
set -euo pipefail

cd "$(dirname "$0")/.."
for port in 15001 15002; do
    if python3 -I -c 'import socket,sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), 0.2)' "$port" 2>/dev/null; then
        echo "skipped: 127.0.0.1:$port is in use" >&2
        exit 0
    fi
done

fake=$(mktemp -d /tmp/hafen-fwdchk.XXXXXX)
trap 'pkill -f "$fake/" 2>/dev/null || true; [[ -n ${KEEP:-} ]] || rm -rf "$fake"' EXIT
mkdir "$fake/bin"
touch "$fake/image.tar"

cat >"$fake/bin/hafend" <<'EOF'
#!/usr/bin/env bash
# Fake hafend: the docker socket as a plain file, the guest's state next to it.
while [[ $# -gt 0 ]]; do
    case $1 in
        --docker-socket) sock=$2; shift 2 ;;
        --console-log) console=$2; shift 2 ;;
        *) shift ;;
    esac
done
dir=$(dirname "$sock")
mkdir -p "$dir/guest/sys/class/net/eth0"
printf 'Iface\tDestination\tGateway\tFlags\nbr0\t0011AC0A\t00000000\t0001\neth0\t00000000\t0140A8C0\t0003\n' >"$dir/guest/route"
threaded=0
if [[ ${HAFEN_EXPERIMENTAL_THREADED_NAPI:-0} == 1 && -z ${FAKE_IGNORE_SWITCH:-} ]]; then
    threaded=1
    echo "[  0.81s]  INFO hafen_init::uplink: threaded NAPI on uplink eth0 (hafen.uplink_napi) enabled=Now threads=[57] cpus=0-1" >"$console"
else
    : >"$console"
fi
[[ -n ${FAKE_BASE_THREADED:-} ]] && threaded=1
echo "$threaded" >"$dir/guest/sys/class/net/eth0/threaded"
touch "$sock"
# Stopping the daemon stops the VM, and with it the container's servers.
sleep 100000 &
trap 'kill $! 2>/dev/null; [[ -f $dir/servers.pid ]] && kill $(cat "$dir/servers.pid") 2>/dev/null; exit 0' TERM
wait
EOF

cat >"$fake/bin/docker" <<'EOF'
#!/usr/bin/env bash
# Fake docker CLI for forward-ab.sh's calls.
[[ $1 == --host ]] || { echo "fake docker: no --host" >&2; exit 2; }
sock=${2#unix://}; dir=$(dirname "$sock"); shift 2
[[ -e $sock ]] || exit 1
case $1 in
    info|load) exit 0 ;;
    image) exit 0 ;;
    rm) [[ -f $dir/servers.pid ]] && kill $(cat "$dir/servers.pid") 2>/dev/null; rm -f "$dir/servers.pid"; exit 0 ;;
    run) ;;
    *) echo "fake docker: unexpected $*" >&2; exit 2 ;;
esac
shift
if [[ $1 == -d ]]; then
    python3 -I "$FAKE_DIR/servers.py" "$dir" &
    echo $! >"$dir/servers.pid"
    echo fake-container
    exit 0
fi
# run --rm --network host IMAGE sh -c SCRIPT
[[ "$1 $2 $3" == "--rm --network host" && $5 == sh && $6 == -c ]] || { echo "fake docker: unexpected run $*" >&2; exit 2; }
script=${7//\/proc\/net\/route/$dir/guest/route}
script=${script//\/sys\/class\/net\//$dir/guest/sys/class/net/}
# The fourth case: something resets the switch while the samples run.
if [[ -n ${FAKE_RESET_DURING:-} && -e $dir/net.txt ]]; then echo 0 >"$dir/guest/sys/class/net/eth0/threaded"; fi
exec sh -c "$script"
EOF

cat >"$fake/servers.py" <<'EOF'
"""socat's part: a sink on 15001, a source of zeros on 15002."""
import socket, socketserver, sys, threading

class Sink(socketserver.BaseRequestHandler):
    def handle(self):
        while self.request.recv(1 << 20):
            pass

class Source(socketserver.BaseRequestHandler):
    def handle(self):
        zeros = bytes(1 << 20)
        try:
            while True:
                self.request.sendall(zeros)
        except OSError:
            pass

socketserver.ThreadingTCPServer.allow_reuse_address = True
socketserver.ThreadingTCPServer.daemon_threads = True
servers = [socketserver.ThreadingTCPServer(("127.0.0.1", p), h) for p, h in ((15001, Sink), (15002, Source))]
for s in servers[1:]:
    threading.Thread(target=s.serve_forever, daemon=True).start()
servers[0].serve_forever()
EOF

cat >"$fake/bin/footprint" <<'EOF'
#!/bin/sh
echo "phys_footprint: 4194304"
EOF
chmod +x "$fake/bin/"*

export FAKE_DIR=$fake
fails=0
run() { # run <name> <expected status: ok|fail> <pattern> [VAR=value...]
    local name=$1 expect=$2 pattern=$3; shift 3
    local before after status=0
    before=$(find /tmp -maxdepth 1 -name 'hafen-fwd.*' 2>/dev/null | wc -l)
    env "$@" PATH="$fake/bin:$PATH" bench/forward-ab.sh --image-tar "$fake/image.tar" --threads 0 \
        --napi-threaded --boots 2 --samples 2 --seconds 1 "$fake/bin/hafend" \
        >"$fake/$name.out" 2>"$fake/$name.err" || status=$?
    after=$(find /tmp -maxdepth 1 -name 'hafen-fwd.*' 2>/dev/null | wc -l)
    local problem=
    if [[ $expect == ok && $status -ne 0 ]]; then problem="exit $status"; fi
    if [[ $expect == fail && $status -eq 0 ]]; then problem="succeeded"; fi
    if ! grep -q -- "$pattern" "$fake/$name.out" "$fake/$name.err"; then problem+=" no '$pattern'"; fi
    if pgrep -f "$fake/bin/hafend|$fake/servers.py" >/dev/null; then problem+=" left processes"; fi
    if ((after > before)); then problem+=" left its scratch directory"; fi
    if [[ -n $problem ]]; then
        echo "FAIL $name:$problem" >&2
        sed 's/^/  | /' "$fake/$name.out" "$fake/$name.err" >&2
        fails=$((fails + 1))
    else
        echo "ok   $name"
    fi
}

run working ok '# verdict: '
# Candidate rows (boots 2 and 3 of ABBA) read threaded 1 on eth0, base rows 0.
awk -F'\t' 'NR > 1 && /^(base|candidate)\t/ {
        want = ($1 == "candidate") ? 1 : 0
        if ($10 != "eth0" || $11 != want) { print "FAIL working: row " $0; bad = 1 }
        n++ }
    END { exit bad || n != 4 }' "$fake/working.out" || { echo "FAIL working: rows" >&2; fails=$((fails + 1)); }
run ignored fail 'switch check failed: eth0: threaded is 0, expected 1' FAKE_IGNORE_SWITCH=1
run base-threaded fail 'switch check failed: eth0: threaded is 1, expected 0' FAKE_BASE_THREADED=1
run reset-during fail 'switch check failed: eth0: threaded is 0, expected 1' FAKE_RESET_DURING=1
python3 -I bench/forward-ab-report.py --self-test 2>&1 | tail -1 | grep -qx OK || {
    echo "FAIL forward-ab-report.py --self-test" >&2; fails=$((fails + 1)); }
((fails == 0)) && echo "forward-ab.sh checks passed"
exit $((fails > 0))
