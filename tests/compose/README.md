# Compose checks

Docker Compose runs on the client: it turns `compose.yaml` into ordinary Docker Engine API
calls. Most of what Compose needs from an engine is therefore covered by the engine's own tests
(the Moby suite in `tests/moby`, the unit and VM tests of `hafen-api-docker`). The checks here run
the real `docker compose` CLI against `hafend` for what only shows up end to end.

## `healthchecks.sh`

```sh
tests/compose/healthchecks.sh [--docker-host unix:///path/to/docker.sock]
```

Runs the project `healthchecks.yaml` (a pinned busybox from Docker Hub, nothing to build) against
a running `hafend` (default `unix://$HOME/.hafen/run/docker.sock`; `DOCKER_HOST` is set for the
script only, no docker context is changed) and checks:

1. `docker compose up --wait`: `db` becomes `healthy`, `web` (`depends_on: db: condition:
   service_healthy`) starts only after `db`'s first passing probe, `nocheck` (`healthcheck:
   disable: true`) runs without health state, and services of an inactive profile are not
   created.
2. `docker compose --profile failing up --wait` fails because `broken` turns `unhealthy`; its
   probe output is in its health log, and `blocked`, which waits for it, is created but never
   started.
3. `docker compose down` removes everything of the project.

It needs bash, the docker CLI with Compose v2.20 or newer (`start_interval`) and python3. Exit
codes: 0 passed, 1 a check failed, 2 setup error.

## What is not covered yet (#51)

The acceptance criterion of #51 is the Compose E2E suite (docker/compose's `pkg/e2e`) green
against Hafen. That suite has not been run against Hafen yet, and several of its areas need
engine features Hafen does not have:

- **`watch`**: not checked against Hafen at all. Its `sync` actions copy files into running
  containers (through `tar` in an exec'd process with attached stdin, or through the archive
  endpoint behind `docker cp`, which Hafen does not serve yet); `rebuild` needs image builds
  (BuildKit). The FSEvents → inotify bridge for bind mounts that file watchers in containers
  rely on exists, but is not the same as Compose's own `watch`.
- **Builds**: `build:` sections and `up --build` need BuildKit/buildx (not available yet).
- **Profiles**: the selection is client-side; `healthchecks.sh` checks only that an inactive
  profile's services are not created and that `--profile` starts them. The suite's own profile
  tests have not been run against Hafen.
- **Other commands** whose endpoints are missing: `compose cp` (archive), `compose top`,
  `compose stats`, `compose pause`/`unpause`, `compose export`.
- The engine side of health checks is also covered by the Moby suite's health tests
  (`cargo xtask moby run`) and by `hafen-api-docker`'s VM test (`cargo xtask vm-test`); both
  run only on an Apple Silicon Mac.
