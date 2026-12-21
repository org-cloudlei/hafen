#!/usr/bin/env bash
# Compose compatibility run (#51) on a private, throw-away hafend: the exercises in this
# directory, then Docker Compose's own E2E suite (`cargo xtask compose run`). See README.md.
#
#   tests/compose/e2e.sh [--hafend PATH] [--kernel PATH] [--rootfs PATH] [--data-template PATH]
#                        [--load ARCHIVE] [--no-exercises] [--no-suite] [-- <cargo xtask compose run options>]
#
# Isolation: hafend gets its own sockets, state database, containers directory, data disk (a
# clone of the template) and console log in a fresh /tmp/hfc.XXXXXX directory, and its own MAC
# file under target/compose/. Nothing of the user's hafend, Docker contexts or credentials is
# read or changed; the suite reaches this daemon only through the `--docker-host` this script
# passes. The exercises use the pinned docker CLI and Compose plugin that
# `cargo xtask compose build` installs, with a private DOCKER_CONFIG.
#
# Defaults: hafend = target/debug/hafend, built and signed with `cargo xtask sign`; kernel,
# rootfs and data template from ~/.hafen/vm (`cargo xtask install-vm`), or HAFEN_KERNEL,
# HAFEN_ROOTFS, HAFEN_DATA_TEMPLATE. Only target/compose is shared with the VM for the suite's
# fixtures and temporary directories. --load preloads a docker save archive (for example
# busybox:1.37.0 for the two exercises) before starting the checks.
#
# Output: the exercises' results, then the suite's summary. Everything of one run is in
# target/compose/runs/<date>/: e2e.json (this script's machine-readable result, written on every
# exit), results.json, summary.md and the test log of the suite (this script sets the suite's
# --out); hafend's log and the guest console in target/compose/hafend/<date>/.
# Exit codes: 0 the exercises passed and, unless --no-suite, the suite's verdict is green
# (`cargo xtask compose verdict`: complete, against Hafen, nothing failed or blocked), 1 an
# exercise failed, 2 setup error or the suite could not run, 3 the exercises passed except checks
# blocked by a missing engine endpoint, 4 the exercises passed but the suite is not green.
set -euo pipefail

hafend=
archive=
kernel=${HAFEN_KERNEL:-$HOME/.hafen/vm/Image}
rootfs=${HAFEN_ROOTFS:-$HOME/.hafen/vm/rootfs.erofs}
template=${HAFEN_DATA_TEMPLATE:-$HOME/.hafen/vm/data.ext4}
exercises=1
suite=1
suite_args=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --hafend) hafend=$2; shift 2 ;;
        --kernel) kernel=$2; shift 2 ;;
        --rootfs) rootfs=$2; shift 2 ;;
        --data-template) template=$2; shift 2 ;;
        --load) archive=$2; shift 2 ;;
        --no-exercises) exercises=0; shift ;;
        --no-suite) suite=0; shift ;;
        --) shift; suite_args=("$@"); break ;;
        -h | --help) sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

cd "$(dirname "$0")/../.."
repo=$(pwd -P)
say() { echo "compose-e2e: $*" >&2; }
setup_error() { say "setup: $*"; exit 2; }

stamp=$(date -u +%Y-%m-%dT%H-%M-%SZ)
logs=$repo/target/compose/hafend/$stamp
run_dir=$repo/target/compose/runs/$stamp
mkdir -p "$logs" "$run_dir"
work=
pid=
exercise_json=()
suite_state=not-run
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
    fi
    wait "$pid" 2>/dev/null || true
    pid=
}
# e2e.json: what this run reached, also after a setup error or an interruption. Only fixed words
# and numbers go into it, so no escaping is needed (paths are relative to the checkout).
write_result() {
    local code=$1 results=null commit
    [[ -f $run_dir/results.json ]] && results="\"target/compose/runs/$stamp/results.json\""
    commit=$(git rev-parse --verify --quiet HEAD 2>/dev/null || true)
    if [[ -n $commit ]]; then commit="\"$commit\""; else commit=null; fi
    local IFS=,
    printf '{"schema":1,"date":"%s","hafen_commit":%s,"exit_code":%d,"exercises":[%s],"suite":{"state":"%s","results":%s},"hafend_logs":"%s"}\n' \
        "$stamp" "$commit" "$code" "${exercise_json[*]-}" \
        "$suite_state" "$results" "target/compose/hafend/$stamp" >"$run_dir/e2e.json"
}
# shellcheck disable=SC2317 # runs from the EXIT trap
cleanup() {
    local code=$?
    stop_daemon
    if [[ -n $work ]]; then
        cp "$work/hafend.log" "$work/console.log" "$logs/" 2>/dev/null || true
        rm -rf "$work"
    fi
    write_result "$code"
    say "hafend logs: $logs"
    say "result: $run_dir/e2e.json (exit code $code)"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || setup_error "needs an Apple Silicon Mac"
for file in "$kernel" "$rootfs" "$template"; do
    [[ -f $file ]] || setup_error "missing $file (cargo xtask install-vm, or --kernel/--rootfs/--data-template)"
done
if [[ -z $hafend ]]; then
    say "building and signing hafend (cargo xtask sign)"
    cargo xtask sign >&2 || setup_error "cargo xtask sign failed"
    hafend=target/debug/hafend
fi
[[ -x $hafend ]] || setup_error "no executable $hafend"
cargo build --quiet --package hafen-cli >&2 || setup_error "cargo build -p hafen-cli failed"
hafen=$repo/target/debug/hafen
say "building the pinned Compose suite, docker CLI and plugin (cargo xtask compose build)"
cargo xtask compose build >&2 || setup_error "cargo xtask compose build failed"

work=$(mktemp -d /tmp/hfc.XXXXXX)

# The docker CLI of this script talks to the private daemon only, with the pinned binaries.
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_HOST=unix://$work/docker.sock
export DOCKER_CONFIG=$work/docker-config
mkdir -p "$DOCKER_CONFIG/cli-plugins"
# A completely empty configuration lets Docker discover a system credential helper.
printf '{"auths":{"placeholder.invalid":{}}}\n' >"$DOCKER_CONFIG/config.json"
cp target/compose/src/bin/build/docker-compose "$DOCKER_CONFIG/cli-plugins/"
export PATH=$repo/target/compose/bin/darwin-arm64:$PATH
export HAFEN_SOCKET=$work/hafend.sock

say "starting a private hafend in $work"
HAFEN_LOG=${HAFEN_LOG:-info} NO_COLOR=1 "$hafend" \
    --socket "$work/hafend.sock" --docker-socket "$work/docker.sock" \
    --state "$work/state/hafen.db" --containers-dir "$work/containers" --share "$repo/target/compose" \
    --kernel "$kernel" --rootfs "$rootfs" --console-log "$work/console.log" \
    --mac-file "$repo/target/compose/mac-address" --data-disk "$work/data.img" \
    --data-template "$template" --data-size 32G \
    >"$work/hafend.log" 2>&1 &
pid=$!
report=
for _ in $(seq 600); do # ready = the VM runs and containerd answered; up to 60 s
    report=$("$hafen" status --json 2>/dev/null || true)
    if grep -q '"vm_state": "running"' <<<"$report" &&
        grep -q '"containerd_version": "' <<<"$report"; then
        break
    fi
    grep -q '"vm_state": "failed"' <<<"$report" && break
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
done
grep -q '"containerd_version": "' <<<"$report" || setup_error "hafend did not become ready: $report"
[[ $(docker version --format '{{.Server.Platform.Name}}') == Hafen* ]] ||
    setup_error "the docker CLI does not reach the private hafend"

if [[ -n $archive ]]; then
    say "loading $archive on the private daemon"
    docker load --input "$archive" || setup_error "cannot load $archive"
fi

status=0
if [[ $exercises == 1 ]]; then
    for exercise in healthchecks lifecycle; do
        say "exercise $exercise"
        set +e
        tests/compose/$exercise.sh --docker-host "$DOCKER_HOST"
        rc=$?
        set -e
        case $rc in
            0) say "exercise $exercise: passed"; state=pass ;;
            3) say "exercise $exercise: passed, with checks BLOCKED by a missing endpoint"
                state=blocked
                [[ $status == 1 ]] || status=3 ;;
            *) say "exercise $exercise: FAILED (exit code $rc)"; state=fail; status=1 ;;
        esac
        exercise_json+=("{\"name\":\"$exercise\",\"state\":\"$state\",\"exit_code\":$rc}")
    done
fi
if [[ $suite == 1 ]]; then
    say "Compose E2E suite"
    suite_state=could-not-run
    # --out last: the run directory is this script's, whatever the suite options say.
    cargo xtask compose run --no-build ${suite_args[@]+"${suite_args[@]}"} \
        --docker-host "$DOCKER_HOST" --out "$run_dir" ||
        { say "the suite could not run"; exit 2; }
    # The verdict, recomputed from results.json: a partial, reference or failing run is not green.
    if cargo xtask compose verdict "$run_dir"; then
        suite_state=green
    else
        suite_state=not-green
        say "the suite ran, but its verdict is not green"
        [[ $status == 1 ]] || status=4
    fi
fi
stop_daemon
exit "$status"
