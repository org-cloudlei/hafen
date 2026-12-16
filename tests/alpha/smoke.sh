#!/usr/bin/env bash
# Internal alpha smoke exercise (#49): a short, repeatable daily workload through the real
# `docker` CLI against a private, throw-away hafend. Runbook: tests/alpha/README.md.
#
#   tests/alpha/smoke.sh [--hafend PATH] [--kernel PATH] [--rootfs PATH] [--data-template PATH]
#                        [--image REF] [--no-egress] [--keep-logs]
#
# Isolation: hafend gets its own sockets, state database, containers directory, MAC file, data
# disk (a clone of the template) and console log in a fresh /tmp/hfa.XXXXXX directory (short:
# Unix socket paths are limited to 104 bytes). The docker CLI gets DOCKER_HOST and a private
# DOCKER_CONFIG for this process only: no docker context, credential helper or other engine is
# read or changed. Bind mounts use a directory under target/alpha/ of this checkout (it must lie
# under /Users, hafend's default share).
#
# Workload: pull, run, user network with DNS, published port reached from the Mac, bind mount
# (read and write), named volume, exec, logs, container egress, then a restart of hafend
# (recovery: containers listed, `unless-stopped` container back, port, volume and image kept),
# then cleanup through the docker CLI, verified empty, and the daemon stopped and its files
# removed. Every step is timed.
#
# Defaults: hafend = target/debug/hafend, built and signed with `cargo xtask sign`; kernel,
# rootfs and data template from ~/.hafen/vm (`cargo xtask install-vm`), or HAFEN_KERNEL,
# HAFEN_ROOTFS, HAFEN_DATA_TEMPLATE. The image is busybox (multi-arch, ~2 MB, Docker Hub).
#
# Output: one JSON summary on stdout (also target/alpha/runs/<UTC time>/summary.json and one line
# in target/alpha/history.jsonl); progress on stderr. Logs of both daemon runs and the guest
# console are kept in the run directory if a step fails (or with --keep-logs).
# Exit codes: 0 every step passed, 1 a step failed, 2 usage or setup error.
set -euo pipefail

hafend=
kernel=${HAFEN_KERNEL:-$HOME/.hafen/vm/Image}
rootfs=${HAFEN_ROOTFS:-$HOME/.hafen/vm/rootfs.erofs}
template=${HAFEN_DATA_TEMPLATE:-$HOME/.hafen/vm/data.ext4}
image=busybox:1.37.0
egress=1
keep_logs=0
while [[ $# -gt 0 ]]; do
    case $1 in
        --hafend) hafend=$2; shift 2 ;;
        --kernel) kernel=$2; shift 2 ;;
        --rootfs) rootfs=$2; shift 2 ;;
        --data-template) template=$2; shift 2 ;;
        --image) image=$2; shift 2 ;;
        --no-egress) egress=0; shift ;;
        --keep-logs) keep_logs=1; shift ;;
        -h | --help) sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

cd "$(dirname "$0")/../.."
repo=$(pwd -P)
say() { echo "alpha: $*" >&2; }
setup_error() { say "setup: $*"; exit 2; }

[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || setup_error "needs an Apple Silicon Mac"
command -v docker >/dev/null || setup_error "no docker CLI on PATH (any recent docker CLI works)"
command -v curl >/dev/null || setup_error "no curl on PATH"
for file in "$kernel" "$rootfs" "$template"; do
    [[ -f $file ]] || setup_error "missing $file (cargo xtask install-vm, or --kernel/--rootfs/--data-template)"
done
case $repo in
    /Users/*) ;;
    *) setup_error "the checkout must lie under /Users: bind mounts need hafend's default share" ;;
esac

if [[ -z $hafend ]]; then
    say "building and signing hafend (cargo xtask sign)"
    cargo xtask sign >&2 || setup_error "cargo xtask sign failed"
    hafend=target/debug/hafend
fi
[[ -x $hafend ]] || setup_error "no executable $hafend"
say "building the hafen CLI"
cargo build --quiet --package hafen-cli >&2 || setup_error "cargo build -p hafen-cli failed"
hafen=$repo/target/debug/hafen

ms() { perl -MTime::HiRes=time -e 'printf "%d", time * 1000'; }
stamp=$(date -u +%Y%m%dT%H%M%SZ)
run_dir=$repo/target/alpha/runs/$stamp
bind=$run_dir/bind
pid=
work=
steps=()
failed=
cleanup() {
    stop_daemon || true
    # An interrupted step leaves its output behind.
    [[ ! -f $run_dir/step.out ]] || mv "$run_dir/step.out" "$run_dir/$failed.txt"
    if [[ -n $failed || $keep_logs == 1 ]]; then
        cp "$work"/hafend-*.log "$work"/console.log "$run_dir/" 2>/dev/null || true
        say "logs kept in $run_dir"
    fi
    [[ -z $work ]] || rm -rf "$work"
    rm -rf "$bind"
}
trap cleanup EXIT
trap 'failed=${failed:-interrupted}; exit 130' INT TERM
mkdir -p "$bind"
work=$(mktemp -d /tmp/hfa.XXXXXX)
nonce=$(openssl rand -hex 8)
docker_cli=$(docker --version | sed -n 's/^Docker version \([^,]*\).*/\1/p')

# The docker CLI of this script talks to the private daemon only.
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_HOST=unix://$work/docker.sock
export DOCKER_CONFIG=$work/docker-config
mkdir -p "$DOCKER_CONFIG"
# With an empty config the CLI would automatically discover a system credential helper.
printf '{"auths":{"placeholder.invalid":{}}}\n' >"$DOCKER_CONFIG/config.json"
export HAFEN_SOCKET=$work/hafend.sock

boot=0
daemon_args=(
    --socket "$work/hafend.sock" --docker-socket "$work/docker.sock"
    --state "$work/state/hafen.db" --containers-dir "$work/containers"
    --kernel "$kernel" --rootfs "$rootfs" --console-log "$work/console.log"
    --mac-file "$repo/target/alpha/mac-address" --data-disk "$work/data.img" --data-template "$template"
    --data-size 8G
)

start_daemon() {
    boot=$((boot + 1))
    HAFEN_LOG=${HAFEN_LOG:-info} NO_COLOR=1 "$hafend" "${daemon_args[@]}" \
        >"$work/hafend-$boot.log" 2>&1 &
    pid=$!
    # Ready = the VM runs and containerd answered; up to 60 s, no fixed sleep.
    local report
    for _ in $(seq 600); do
        report=$("$hafen" status --json 2>/dev/null || true)
        if grep -q '"vm_state": "running"' <<<"$report" &&
            grep -q '"containerd_version": "' <<<"$report"; then
            return 0
        fi
        grep -q '"vm_state": "failed"' <<<"$report" && break
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    say "hafend did not become ready: $report"
    return 1
}

stop_daemon() { # SIGTERM, then up to 30 s for the orderly shutdown (containers, VM)
    [[ -n $pid ]] || return 0
    kill -TERM "$pid" 2>/dev/null || true
    for _ in $(seq 300); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    if kill -0 "$pid" 2>/dev/null; then
        say "hafend did not stop within 30 s; killing it"
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
        pid=
        return 1
    fi
    wait "$pid" 2>/dev/null || true
    pid=
}


# step NAME: runs check_NAME, records its result and duration, and stops the exercise at the first
# failure (later steps depend on earlier ones). Checks run in a subshell with `set -e`, so any
# failing command fails the step; the daemon steps change $pid and run in this shell instead.
step() {
    local name=$1 start rc
    start=$(ms)
    say "▶ $name"
    set +e
    case $name in
        boot | restart | stop) "check_$name" >"$run_dir/step.out" 2>&1 ;;
        *) (set -e; "check_$name") >"$run_dir/step.out" 2>&1 ;;
    esac
    rc=$?
    set -e
    steps+=("{\"name\":\"$name\",\"ok\":$([[ $rc == 0 ]] && echo true || echo false),\"ms\":$(($(ms) - start))}")
    if [[ $rc != 0 ]]; then
        failed=$name
        say "✗ $name failed:"
        sed 's/^/    /' "$run_dir/step.out" >&2
        mv "$run_dir/step.out" "$run_dir/failure.txt"
    fi
    rm -f "$run_dir/step.out"
}

expect() { # expect WANT COMMAND…: the command's output contains WANT
    local want=$1 got
    shift
    got=$("$@") || { echo "command failed: $*"; echo "$got"; return 1; }
    grep -qF -- "$want" <<<"$got" || { echo "expected '$want' from: $*"; echo "got: $got"; return 1; }
}

host_port() { docker port hfa-web 80/tcp | head -1 | sed 's/.*://'; }
fetch_port() { # the web container answers on its published port at 127.0.0.1 (up to 10 s)
    local port
    port=$(host_port)
    [[ -n $port ]] || { echo "no published port"; return 1; }
    for _ in $(seq 100); do
        curl -fsS --max-time 2 "http://127.0.0.1:$port/" 2>/dev/null | grep -qF "$nonce" && return 0
        sleep 0.1
    done
    echo "http://127.0.0.1:$port/ did not answer with the bind-mounted page"
    curl -sS --max-time 2 "http://127.0.0.1:$port/" || true
    return 1
}

check_boot() { start_daemon; }
check_api() { # also guards against talking to any other engine
    expect "Hafen" docker version --format '{{.Server.Platform.Name}}'
    expect "Hafen" docker info --format '{{.OperatingSystem}}'
}
check_pull() { docker pull --quiet "$image"; }
check_run() { expect "hello-$nonce" docker run --rm "$image" echo "hello-$nonce"; }
check_network() { docker network create hfa-net; }
check_port() {
    printf '%s\n' "$nonce" >"$bind/index.html"
    docker run -d --name hfa-web --network hfa-net --restart unless-stopped \
        -p 127.0.0.1::80 -v "$bind:/www:ro" "$image" httpd -f -p 80 -h /www
    fetch_port
}
check_dns() {
    expect "$nonce" docker run --rm --network hfa-net "$image" wget -q -O - http://hfa-web/
}
check_bind_write() {
    docker run --rm -v "$bind:/out" "$image" sh -c "echo written-$nonce > /out/from-container"
    grep -qF "written-$nonce" "$bind/from-container"
}
check_volume() {
    docker volume create hfa-data
    docker run --rm -v hfa-data:/data "$image" sh -c "echo vol-$nonce > /data/file"
    expect "vol-$nonce" docker run --rm -v hfa-data:/data:ro "$image" cat /data/file
}
check_exec() { expect "$nonce" docker exec hfa-web cat /www/index.html; }
check_logs() {
    docker run -d --name hfa-log "$image" sh -c "echo first; echo last-$nonce"
    expect 0 docker wait hfa-log
    expect "last-$nonce" docker logs hfa-log
}
check_export() { # docker export | docker import: the image runs; the volume stays out of the archive
    docker run --name hfa-export -v hfa-data:/data "$image" \
        sh -c "echo export-$nonce > /exported && ln -s exported /link"
    docker export hfa-export >"$run_dir/export.tar"
    tar -tf "$run_dir/export.tar" | grep -qx exported || { echo "/exported not in the archive"; return 1; }
    ! tar -tf "$run_dir/export.tar" | grep -q '^data/.' || { echo "volume content in the archive"; return 1; }
    rm -f "$run_dir/export.tar"
    docker export hfa-export | docker import - "hfa-exported:$nonce"
    expect "export-$nonce" docker run --rm "hfa-exported:$nonce" cat /link
    docker rm hfa-export
    docker rmi "hfa-exported:$nonce"
}
check_egress() {
    docker run --rm "$image" wget -q -O /dev/null http://deb.debian.org/debian/
}
check_restart() {
    stop_daemon || return 1
    # The daemon removes its sockets on the way out.
    [[ ! -e $work/docker.sock && ! -e $work/hafend.sock ]] || { echo "sockets left behind"; return 1; }
    start_daemon
}
check_recovery() {
    expect hfa-log docker ps -a --format '{{.Names}}'
    local state
    for _ in $(seq 300); do # unless-stopped: started again once the VM is up (up to 30 s)
        state=$(docker inspect --format "{{.State.Status}}" hfa-web || true)
        [[ $state == running ]] && break
        sleep 0.1
    done
    [[ $state == running ]] || { echo "hfa-web is $state after the restart"; return 1; }
    fetch_port
    expect "vol-$nonce" docker run --rm -v hfa-data:/data:ro "$image" cat /data/file
    expect "last-$nonce" docker logs hfa-log
}
check_cleanup() {
    docker rm -f hfa-web hfa-log
    docker network rm hfa-net
    docker volume rm hfa-data
    docker rmi "$image"
    [[ -z $(docker ps -aq) ]] || { echo "containers left:"; docker ps -a; return 1; }
    [[ -z $(docker volume ls -q) ]] || { echo "volumes left:"; docker volume ls; return 1; }
    [[ -z $(docker images -q) ]] || { echo "images left:"; docker images; return 1; }
    ! docker network ls --format '{{.Name}}' | grep -qx hfa-net || { echo "network left"; return 1; }
}
check_stop() {
    local daemon=$pid
    stop_daemon || return 1
    ! kill -0 "$daemon" 2>/dev/null || { echo "hafend $daemon still runs"; return 1; }
    [[ ! -e $work/docker.sock && ! -e $work/hafend.sock ]] || { echo "sockets left behind"; return 1; }
}

for name in boot api pull run network port dns bind_write volume exec logs export egress restart \
    recovery cleanup stop; do
    [[ -z $failed ]] || break
    [[ $name == egress && $egress == 0 ]] && continue
    step "$name"
done

commit=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
[[ -z $(git status --porcelain 2>/dev/null) ]] || commit=$commit-dirty
joined=$(IFS=,; echo "${steps[*]}")
summary=$(printf '{"date":"%s","commit":"%s","macos":"%s","docker_cli":"%s","image":"%s","result":"%s","failed_step":%s,"steps":[%s]}' \
    "$stamp" "$commit" "$(sw_vers -productVersion)" \
    "$docker_cli" "$image" \
    "$([[ -z $failed ]] && echo pass || echo fail)" \
    "$([[ -z $failed ]] && echo null || echo "\"$failed\"")" "$joined")
printf '%s\n' "$summary" >"$run_dir/summary.json"
printf '%s\n' "$summary" >>"$repo/target/alpha/history.jsonl"
printf '%s\n' "$summary"
if [[ -n $failed ]]; then
    say "FAILED at step '$failed' (run directory: $run_dir)"
    exit 1
fi
say "all steps passed (run directory: $run_dir)"
