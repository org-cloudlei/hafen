#!/usr/bin/env bash
# Image selection, export and login exercise (#122) through the real `docker` CLI against a
# running hafend.
#
#   tests/images/cli.sh [--docker-host unix:///path/to/docker.sock]
#
# Checks, in order:
#   1. `docker images REPO` and `-q`: with busybox tagged into two repositories of this run, each
#      repository lists one image with only its own tags; a missing tag and unknown filters
#      behave as in Docker (nothing listed, `invalid filter`).
#   2. `docker save` by the short ID from `docker images -q REPO` and by `REPO:TAG`: the archive
#      has `index.json`, `manifest.json` and the image's blob; `docker load` takes it back.
#   3. `docker rmi REPO@DIGEST` removes only that repository's name; `docker rmi " "` is refused
#      with `image name cannot be blank`.
#   4. `docker login` to Docker Hub with a made-up user is refused with Docker's message.
#   5. Only if HAFEN_TEST_HUB_USERNAME and HAFEN_TEST_HUB_TOKEN are set (a test account and an
#      access token for it, never a personal account): `docker login` to Docker Hub succeeds and
#      `docker logout` works. Otherwise the step reports `not checked`.
#
# The engine defaults to hafend's Docker socket ($HOME/.hafen/run/docker.sock). DOCKER_HOST and
# DOCKER_CONFIG are set for this process only: the CLI gets a fresh config directory that pins
# the file credential store, so no docker context, credential helper or keychain is read or
# changed, and the directory (with any stored login) is removed at the end. Credentials are
# passed on stdin and never printed. Pulls busybox:1.37.0 from Docker Hub if the engine does not
# have it; every image name this run creates is removed at the end, even if a check fails.
# Needs bash and the docker CLI.
# Exit codes: 0 every check passed, 1 a check failed, 2 usage or setup error.
set -euo pipefail

docker_host=unix://$HOME/.hafen/run/docker.sock
while [[ $# -gt 0 ]]; do
    case $1 in
        --docker-host) docker_host=$2; shift 2 ;;
        -h | --help) sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

say() { echo "images: $*" >&2; }
fail() { say "FAILED: $*"; exit 1; }
command -v docker >/dev/null || { say "setup: no docker CLI on PATH"; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/hafen-images.XXXXXX")
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_HOST=$docker_host
export DOCKER_CONFIG=$work/config
mkdir -p "$DOCKER_CONFIG"
# Empty auths and credHelpers let the CLI select the system credential helper, including
# for logout. A dummy entry keeps authentication in this disposable file on macOS, too.
printf '{"auths":{"placeholder.invalid":{}}}\n' >"$DOCKER_CONFIG/config.json"
docker version >/dev/null 2>&1 || { rm -rf "$work"; say "setup: no engine at $DOCKER_HOST"; exit 2; }

image=busybox:1.37.0
run=hafen-images-$$
first=$run-a
second=$run-b
cleanup() {
    docker rmi "$first:v1" "$first:v2" "$second:v1" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker pull --quiet "$image" >/dev/null || { say "setup: cannot pull $image"; exit 2; }
fi

say "1/5 docker images REPO"
docker tag "$image" "$first:v1"
docker tag "$image" "$first:v2"
docker tag "$image" "$second:v1"
# Docker CLI 28 and 29 can print the same ID once per tag in quiet mode. Check image identity
# here and the exact list of tags below, independently of that presentation choice.
ids=$(docker images -q --no-trunc "$first" | sort -u)
[[ $(printf '%s\n' "$ids" | grep -c .) == 1 ]] || fail "docker images -q $first listed: $ids"
id=$ids
[[ $id == sha256:* ]] || fail "not an image ID: $id"
tags=$(docker images --format '{{.Repository}}:{{.Tag}}' "$first" | sort | tr '\n' ' ')
[[ $tags == "$first:v1 $first:v2 " ]] || fail "docker images $first listed: $tags"
tags=$(docker images --format '{{.Repository}}:{{.Tag}}' "$first:v1" | tr '\n' ' ')
[[ $tags == "$first:v1 " ]] || fail "docker images $first:v1 listed: $tags"
[[ -z $(docker images -q "$first:v3") ]] || fail "docker images $first:v3 listed something"
tags=$(docker images --format '{{.Repository}}:{{.Tag}}' --filter "reference=$run-*:v1" | sort |
    tr '\n' ' ')
[[ $tags == "$first:v1 $second:v1 " ]] || fail "reference=$run-*:v1 listed: $tags"
if out=$(docker images -f FOO=123 2>&1); then fail "docker images -f FOO=123 succeeded"; fi
[[ $out == *"invalid filter"* ]] || fail "docker images -f FOO=123: $out"
if out=$(docker images -f dangling=invalid 2>&1); then fail "dangling=invalid succeeded"; fi
[[ $out == *"invalid filter"* ]] || fail "docker images -f dangling=invalid: $out"

say "2/5 docker save by short ID and by tag"
short=$(docker images -q "$first" | sort -u)
[[ $(printf '%s\n' "$short" | grep -c .) == 1 ]] || fail "docker images -q $first listed: $short"
docker save "$short" -o "$work/by-id.tar"
entries=$(tar -tf "$work/by-id.tar")
for entry in index.json manifest.json "blobs/sha256/${id#sha256:}"; do
    printf '%s\n' "$entries" | grep -qx "$entry" || fail "docker save $short has no $entry"
done
docker save "$first:v1" -o "$work/by-tag.tar"
tar -tf "$work/by-tag.tar" | grep -qx index.json || fail "docker save $first:v1 has no index.json"
loaded=$(docker load -i "$work/by-tag.tar")
[[ $loaded == *"Loaded image: $first:v1"* ]] || fail "docker load: $loaded"

say "3/5 docker rmi REPO@DIGEST"
removed=$(docker rmi "$second@$id")
[[ $removed == *"Untagged: $second:v1"* && $removed != *Deleted* ]] ||
    fail "docker rmi $second@$id: $removed"
docker image inspect "$first:v1" >/dev/null || fail "$first:v1 went with $second"
if out=$(docker rmi " " 2>&1); then fail "docker rmi \" \" succeeded"; fi
[[ $out == *"image name cannot be blank"* ]] || fail "docker rmi \" \": $out"

say "4/5 docker login to Docker Hub with a made-up user"
if out=$(printf 'wrong' | docker login --username hafen-test-no-such-user --password-stdin 2>&1); then
    fail "a made-up user logged in"
fi
[[ $out == *"incorrect username or password"* ]] || fail "docker login (made-up user): $out"

say "5/5 docker login to Docker Hub with the test account"
hub=not-checked
if [[ -n ${HAFEN_TEST_HUB_USERNAME:-} && -n ${HAFEN_TEST_HUB_TOKEN:-} ]]; then
    if ! out=$(printf '%s' "$HAFEN_TEST_HUB_TOKEN" |
        docker login --username "$HAFEN_TEST_HUB_USERNAME" --password-stdin 2>&1); then
        fail "docker login (test account): ${out//"$HAFEN_TEST_HUB_TOKEN"/***}"
    fi
    [[ $out == *"Login Succeeded"* ]] || fail "docker login (test account): no 'Login Succeeded'"
    grep -q '"auth"' "$DOCKER_CONFIG/config.json" || fail "the login was not stored in $DOCKER_CONFIG"
    docker logout >/dev/null || fail "docker logout"
    if grep -q '"auth"' "$DOCKER_CONFIG/config.json"; then
        fail "docker logout left the login in the temporary config"
    fi
    hub=succeeded
else
    say "HAFEN_TEST_HUB_USERNAME/HAFEN_TEST_HUB_TOKEN not set: a successful Docker Hub login is not checked"
fi

say "passed (Docker Hub login with the test account: $hub)"
