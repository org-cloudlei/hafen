#!/usr/bin/env bash
# Compose lifecycle exercise (#51) through the real `docker compose` CLI against a running
# hafend. Project file: tests/compose/lifecycle.yaml (busybox only, nothing to build).
#
#   tests/compose/lifecycle.sh [--docker-host unix:///path/to/docker.sock]
#
# Checks, in order:
#   1. `up`: `after` starts only once `once` exited 0 (service_completed_successfully); the
#      inactive `tools` profile creates nothing; containers, networks and the volume carry
#      Compose's project labels next to their own, and label filters find exactly them.
#   2. Service DNS on the project network, `exec`, `logs`.
#   3. `stop`/`start`/`restart`/`kill` of single services.
#   4. `run --rm`: a one-off container of a profiled service runs and is removed.
#   5. `up` again: unchanged services are kept, a changed one is recreated with its volume data.
#   6. `--scale`: numbered replicas up and back down.
#   7. `watch`: the `restart` action restarts the service; the `sync` action copies a file in.
#      `sync` goes through PUT /containers/{id}/archive: an engine without it reports the check
#      as BLOCKED (exit code 3), never as passed.
#   8. `down --volumes --remove-orphans`: no container, network or volume of the project is left.
#
# The engine defaults to hafend's Docker socket ($HOME/.hafen/run/docker.sock). DOCKER_HOST is
# set for this process only: no docker context or other engine is read or changed. Pulls
# busybox:1.37.0 from Docker Hub if the engine does not have it. Everything belongs to a project
# named hafen-compose-life-<pid>, removed at the end even if a check fails.
# Needs bash (3.2 works), the docker CLI with Compose v2.22 or newer (`watch`, `develop`), python3 (time
# comparisons) and curl (the archive endpoint probe).
# Exit codes: 0 every check passed, 1 a check failed, 2 usage or setup error, 3 every check that
# ran passed but some were blocked by a missing engine endpoint (named in the output).
set -euo pipefail

docker_host=unix://$HOME/.hafen/run/docker.sock
while [[ $# -gt 0 ]]; do
    case $1 in
        --docker-host) docker_host=$2; shift 2 ;;
        -h | --help) sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

here=$(cd "$(dirname "$0")" && pwd -P)
say() { echo "compose: $*" >&2; }
fail() { say "FAILED: $*"; exit 1; }
command -v docker >/dev/null || { say "setup: no docker CLI on PATH"; exit 2; }
command -v python3 >/dev/null || { say "setup: no python3 on PATH"; exit 2; }
command -v curl >/dev/null || { say "setup: no curl on PATH"; exit 2; }
export DOCKER_HOST=$docker_host
unset DOCKER_CONTEXT
docker version >/dev/null 2>&1 || { say "setup: no engine at $DOCKER_HOST"; exit 2; }
docker compose version >/dev/null 2>&1 || { say "setup: no docker compose plugin"; exit 2; }

project=hafen-compose-life-$$
# The physical path: Compose records it in a label (macOS's /var is a link to /private/var).
dir=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/hafen-compose-life.XXXXXX")" && pwd -P)
cp "$here/lifecycle.yaml" "$dir/compose.yaml"
mkdir -p "$dir/watch/sync"
echo 0 >"$dir/watch/restart.txt"
compose() { docker compose --project-name "$project" --project-directory "$dir" "$@"; }
watcher=
cleanup() {
    [[ -z $watcher ]] || kill "$watcher" 2>/dev/null || true
    compose --profile tools down --volumes --remove-orphans >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT
blocked=()

# `docker inspect` field of the project's container `<service>-<n>` (n defaults to 1).
field() { docker inspect --format "$2" "$project-$1"; }
label() { field "$1" "{{index .Config.Labels \"$2\"}}"; }
state() { field "$1" '{{.State.Status}}'; }
count() { grep -c . || true; }
# `GET <path>` on the engine's API; prints the body, then the HTTP status.
api_get() {
    local socket=()
    local base=${DOCKER_HOST/#tcp:/http:}
    if [[ $DOCKER_HOST == unix://* ]]; then
        socket=(--unix-socket "${DOCKER_HOST#unix://}")
        base=http://localhost
    fi
    curl --silent --show-error ${socket[@]+"${socket[@]}"} --write-out '%{http_code}\n' --output - "$base$1"
}
# Whether the engine serves the archive endpoint (`docker cp`): an unknown route answers 404
# "page not found", a missing path inside the container another 404.
serves_archive() { ! api_get "/containers/$1/archive?path=/" | grep -q "page not found"; }
# Waits up to $1 seconds for "$2…" (a command) to succeed.
wait_for() {
    local seconds=$1
    shift
    for _ in $(seq $((seconds * 4))); do
        "$@" >/dev/null 2>&1 && return 0
        sleep 0.25
    done
    return 1
}

say "1/8 up ($project)"
compose up --detach || fail "up failed"
for service in app-1 worker-1 after-1; do
    [[ $(state "$service") == running ]] || fail "$service is $(state "$service"), not running"
done
[[ $(state once-1) == exited && $(field once-1 '{{.State.ExitCode}}') == 0 ]] ||
    fail "once is $(state once-1) with exit code $(field once-1 '{{.State.ExitCode}}')"
# after started only after once had finished.
docker inspect "$project-once-1" "$project-after-1" | python3 -c '
import json, sys
from datetime import datetime

def parse(text):
    # Go writes RFC 3339 with up to nine fraction digits (none if zero); Python reads six.
    body, zone = (text[:-1], "+00:00") if text.endswith("Z") else (text[:-6], text[-6:])
    head, _, fraction = body.partition(".")
    return datetime.fromisoformat(head + "." + fraction[:6].ljust(6, "0") + zone)

once, after = json.load(sys.stdin)
if parse(after["State"]["StartedAt"]) < parse(once["State"]["FinishedAt"]):
    sys.exit("after started before once finished")
' || fail "start order"
! docker inspect "$project-job-1" >/dev/null 2>&1 || fail "the inactive profile's job exists"
for pair in \
    "com.docker.compose.project=$project" \
    "com.docker.compose.service=app" \
    "com.docker.compose.container-number=1" \
    "com.docker.compose.oneoff=False" \
    "com.docker.compose.project.working_dir=$dir" \
    "com.example.role=app"; do
    [[ $(label app-1 "${pair%%=*}") == "${pair#*=}" ]] ||
        fail "app's label ${pair%%=*} is '$(label app-1 "${pair%%=*}")', not '${pair#*=}'"
done
for key in com.docker.compose.config-hash com.docker.compose.version com.docker.compose.image \
    com.docker.compose.project.config_files; do
    [[ -n $(label app-1 "$key") ]] || fail "app has no $key label"
done
[[ $(label after-1 com.docker.compose.depends_on) == once:service_completed_successfully:* ]] ||
    fail "after's depends_on label is '$(label after-1 com.docker.compose.depends_on)'"
by_project="label=com.docker.compose.project=$project"
[[ $(docker ps --all --quiet --filter "$by_project" | count) == 4 ]] ||
    fail "label filter finds $(docker ps --all --quiet --filter "$by_project" | count) containers, not 4"
[[ $(docker ps --quiet --filter "$by_project" --filter label=com.docker.compose.service=app | count) == 1 ]] ||
    fail "two label filters do not select app alone"
net_label() { docker network inspect --format "{{index .Labels \"$2\"}}" "${project}_$1"; }
[[ $(net_label back com.docker.compose.network) == back &&
    $(net_label back com.docker.compose.project) == "$project" &&
    $(net_label back com.example.net) == back ]] ||
    fail "network back has labels $(docker network inspect --format '{{json .Labels}}' "${project}_back")"
[[ $(docker network ls --quiet --filter "$by_project" | count) == 2 ]] ||
    fail "label filter finds $(docker network ls --quiet --filter "$by_project" | count) networks, not 2"
vol_label() { docker volume inspect --format "{{index .Labels \"$1\"}}" "${project}_data"; }
[[ $(vol_label com.docker.compose.volume) == data && $(vol_label com.docker.compose.project) == "$project" &&
    $(vol_label com.example.vol) == data ]] ||
    fail "volume data has labels $(docker volume inspect --format '{{json .Labels}}' "${project}_data")"
[[ $(docker volume ls --quiet --filter "$by_project" | count) == 1 ]] ||
    fail "label filter finds $(docker volume ls --quiet --filter "$by_project" | count) volumes, not 1"
compose ls --all --format json | grep -q "\"Name\":\"$project\"" || fail "compose ls does not list $project"

say "2/8 DNS, exec, logs"
compose exec -T app nslookup worker >/dev/null || fail "app cannot resolve worker"
compose exec -T app nslookup "$project-worker-1" >/dev/null || fail "app cannot resolve $project-worker-1"
# shellcheck disable=SC2016 # expanded in the container
[[ $(compose exec -T app sh -c 'echo "$GREETING"') == hello ]] || fail "exec does not see GREETING"
compose logs once | grep -q once-done || fail "logs of once lack its output: $(compose logs once)"

say "3/8 stop, start, restart, kill"
compose stop app
[[ $(state app-1) == exited ]] || fail "app is $(state app-1) after stop"
[[ $(state worker-1) == running ]] || fail "stopping app stopped worker"
compose start app
[[ $(state app-1) == running ]] || fail "app is $(state app-1) after start"
started=$(field worker-1 '{{.State.StartedAt}}')
compose restart worker
[[ $(state worker-1) == running && $(field worker-1 '{{.State.StartedAt}}') != "$started" ]] ||
    fail "restart did not restart worker"
compose kill --signal SIGKILL worker
[[ $(state worker-1) == exited && $(field worker-1 '{{.State.ExitCode}}') == 137 ]] ||
    fail "worker is $(state worker-1) with exit code $(field worker-1 '{{.State.ExitCode}}') after kill"
compose start worker

say "4/8 run --rm"
[[ $(compose run --rm job | tr -d '\r') == job-ran ]] || fail "run --rm job did not print job-ran"
[[ -z $(docker ps --all --quiet --filter "$by_project" --filter label=com.docker.compose.oneoff=True) ]] ||
    fail "the one-off container of run --rm is left"

say "5/8 up keeps unchanged services, recreates changed ones"
compose exec -T app sh -c 'echo kept >/data/file'
app_id=$(field app-1 '{{.Id}}')
worker_id=$(field worker-1 '{{.Id}}')
compose up --detach
[[ $(field app-1 '{{.Id}}') == "$app_id" && $(field worker-1 '{{.Id}}') == "$worker_id" ]] ||
    fail "up recreated unchanged services"
GREETING=changed compose up --detach app
[[ $(field app-1 '{{.Id}}') != "$app_id" ]] || fail "changing GREETING did not recreate app"
# shellcheck disable=SC2016 # expanded in the container
[[ $(compose exec -T app sh -c 'echo "$GREETING"; cat /data/file') == $'changed\nkept' ]] ||
    fail "the recreated app lost its environment or its volume data"
[[ $(field worker-1 '{{.Id}}') == "$worker_id" ]] || fail "recreating app recreated worker"

say "6/8 --scale"
compose up --detach --scale worker=3 worker
for n in 1 2 3; do
    [[ $(state "worker-$n") == running && $(label "worker-$n" com.docker.compose.container-number) == "$n" ]] ||
        fail "worker-$n is $(state "worker-$n") with number $(label "worker-$n" com.docker.compose.container-number)"
done
compose up --detach --scale worker=1 worker
[[ $(compose ps --quiet worker | count) == 1 ]] || fail "scaling down left $(compose ps --quiet worker | count) workers"
! docker inspect "$project-worker-3" >/dev/null 2>&1 || fail "worker-3 is left after scaling down"

say "7/8 watch"
compose watch --no-up app >"$dir/watch.log" 2>&1 &
watcher=$!
wait_for 30 grep -q "Watch enabled" "$dir/watch.log" || fail "watch did not start: $(cat "$dir/watch.log")"
started=$(field app-1 '{{.State.StartedAt}}')
echo 1 >"$dir/watch/restart.txt"
restarted() { [[ $(field app-1 '{{.State.StartedAt}}') != "$started" && $(state app-1) == running ]]; }
wait_for 30 restarted || fail "watch did not restart app: $(cat "$dir/watch.log")"
echo synced >"$dir/watch/sync/hello.txt"
synced() { [[ $(compose exec -T app cat /synced/hello.txt) == synced ]]; }
if wait_for 30 synced; then
    :
elif ! serves_archive "$project-app-1"; then
    say "BLOCKED: watch sync needs PUT /containers/{id}/archive, which the engine does not serve"
    blocked+=("watch sync (archive)")
else
    fail "watch did not sync hello.txt: $(cat "$dir/watch.log")"
fi
kill "$watcher" 2>/dev/null || true
wait "$watcher" 2>/dev/null || true
watcher=

say "8/8 down"
compose --profile tools down --volumes --remove-orphans
[[ -z $(docker ps --all --quiet --filter "$by_project") ]] || fail "containers left"
[[ -z $(docker network ls --quiet --filter "$by_project") ]] || fail "networks left"
[[ -z $(docker volume ls --quiet --filter "$by_project") ]] || fail "volumes left"
trap - EXIT
rm -rf "$dir"
if [[ ${#blocked[@]} -gt 0 ]]; then
    say "every check that ran passed; BLOCKED by a missing endpoint: ${blocked[*]}"
    exit 3
fi
say "all checks passed"
