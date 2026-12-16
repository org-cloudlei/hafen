#!/usr/bin/env bash
# Compose health check exercise (#51) through the real `docker compose` CLI against a running
# hafend. Project file: tests/compose/healthchecks.yaml (busybox only, nothing to build).
#
#   tests/compose/healthchecks.sh [--docker-host unix:///path/to/docker.sock]
#
# Checks, in order:
#   1. `up --wait`: `db` turns healthy, `web` (depends_on db: service_healthy) starts only after
#      that, `nocheck` (healthcheck: disable) runs without health state; the `failing` profile's
#      services are not created.
#   2. `--profile failing up`: `broken` turns unhealthy, so `up` fails and `blocked` (depends_on
#      broken: service_healthy) is created but never started.
#   3. `down`: the project's containers and network are gone.
#
# The engine defaults to hafend's Docker socket ($HOME/.hafen/run/docker.sock). DOCKER_HOST is
# set for this process only: no docker context or other engine is read or changed. Pulls
# busybox:1.37.0 from Docker Hub if the engine does not have it. Every container belongs to a
# project named hafen-compose-health-<pid>, removed at the end even if a check fails.
# Needs bash, the docker CLI with Compose v2.20 or newer, and python3 (time comparisons).
# Exit codes: 0 every check passed, 1 a check failed, 2 usage or setup error.
set -euo pipefail

docker_host=unix://$HOME/.hafen/run/docker.sock
while [[ $# -gt 0 ]]; do
    case $1 in
        --docker-host) docker_host=$2; shift 2 ;;
        -h | --help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

cd "$(dirname "$0")"
say() { echo "compose: $*" >&2; }
fail() { say "FAILED: $*"; exit 1; }
command -v docker >/dev/null || { say "setup: no docker CLI on PATH"; exit 2; }
command -v python3 >/dev/null || { say "setup: no python3 on PATH"; exit 2; }
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_HOST=$docker_host
docker version >/dev/null 2>&1 || { say "setup: no engine at $DOCKER_HOST"; exit 2; }
docker compose version >/dev/null 2>&1 || { say "setup: no docker compose plugin"; exit 2; }

project=hafen-compose-health-$$
compose() { docker compose --project-name "$project" --file healthchecks.yaml "$@"; }
cleanup() { compose --profile failing down --volumes --remove-orphans >/dev/null 2>&1 || true; }
trap cleanup EXIT

# `docker inspect` field of the project's container for `service`.
field() { docker inspect --format "$2" "$project-$1-1"; }
health() { field "$1" '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}'; }

say "1/3 up --wait ($project)"
# Compose v2.40.3 falls back to running only for a nil Config.Healthcheck. A disabled
# check has Test=["NONE"] and no State.Health, so --wait rejects it even when running.
compose up --detach --wait --wait-timeout 60 db web || fail "up --wait did not report db and web ready"
compose up --detach nocheck || fail "could not start nocheck"
[[ $(field nocheck '{{.State.Status}}') == running ]] || fail "nocheck is not running"
[[ $(health db) == healthy ]] || fail "db is $(health db), not healthy"
[[ $(field web '{{.State.Status}}') == running ]] || fail "web is not running"
[[ $(health nocheck) == none ]] || fail "nocheck has health state $(health nocheck)"
[[ $(field nocheck '{{json .Config.Healthcheck.Test}}') == '["NONE"]' ]] ||
    fail "nocheck's Healthcheck.Test is $(field nocheck '{{json .Config.Healthcheck.Test}}')"
# web started after db's first passing probe ended.
docker inspect "$project-db-1" "$project-web-1" | python3 -c '
import json, sys
from datetime import datetime

def parse(text):
    # Go writes RFC 3339 with up to nine fraction digits (none if zero); Python reads six.
    body, zone = (text[:-1], "+00:00") if text.endswith("Z") else (text[:-6], text[-6:])
    head, _, fraction = body.partition(".")
    micros = fraction[:6].ljust(6, "0")
    return datetime.fromisoformat(head + "." + micros + zone)

db, web = json.load(sys.stdin)
passed = [r for r in db["State"]["Health"]["Log"] if r["ExitCode"] == 0]
if not passed:
    sys.exit("db has no passing probe in its log")
if parse(web["State"]["StartedAt"]) < parse(passed[0]["End"]):
    sys.exit("web started before db was healthy")
' || fail "start order"
if docker inspect "$project-broken-1" >/dev/null 2>&1; then
    fail "a service of an inactive profile was created"
fi

say "2/3 --profile failing up (must fail: broken never becomes healthy)"
if compose --profile failing up --detach --wait --wait-timeout 60 broken blocked 2>"${TMPDIR:-/tmp}/$project.err"; then
    fail "up succeeded although broken is unhealthy"
fi
grep -q "unhealthy" "${TMPDIR:-/tmp}/$project.err" ||
    fail "up failed for another reason: $(cat "${TMPDIR:-/tmp}/$project.err")"
rm -f "${TMPDIR:-/tmp}/$project.err"
[[ $(health broken) == unhealthy ]] || fail "broken is $(health broken), not unhealthy"
[[ $(field broken '{{(index .State.Health.Log 0).Output}}') == "not ready" ]] ||
    fail "broken's probe output is $(field broken '{{json .State.Health.Log}}')"
[[ $(field blocked '{{.State.Status}}') == created ]] ||
    fail "blocked is $(field blocked '{{.State.Status}}'), not created"

say "3/3 down"
compose --profile failing down --volumes --remove-orphans
left=$(docker ps --all --quiet --filter "label=com.docker.compose.project=$project")
[[ -z $left ]] || fail "containers left: $left"
trap - EXIT
say "all checks passed"
