---
title: Project status
description: What Hafen can do today and what is planned for v1.0.
---

Hafen has a working local engine, CLI and desktop prototype on Apple Silicon. Work on
**Phase 0 (Foundation)** and **Phase 1 (Engine MVP)** is ongoing. Follow
[Getting started](../getting-started/) to run a development build. The roadmap is in
[PLAN.md](https://github.com/org-cloudlei/hafen/blob/main/PLAN.md).

See the [engine comparison](../../compatibility/mac-results/) for Docker test outcomes
and [Mac measurements](../../benchmarks/mac-results/) for startup, memory, networking
and file sharing. Multi-platform builds and local Compose exercises are available while
Phase 2 compatibility work continues.

## Works today

- `cargo xtask dev` builds Hafen from source, starts a local engine if needed and opens the
  Mac app. The app shows engine and VM status, lists containers, and lets you start, stop
  and restart a container or follow its logs. Use the Docker CLI to create a container.
  Closing the app leaves the engine and containers running.
- `hafen doctor`: checks whether the system is supported.
- `hafen status`: queries the `hafend` daemon over its gRPC API.
- `hafen bench`: benchmarks installed container engines through their Docker API.
- The Docker Engine API on `~/.hafen/run/docker.sock`: `docker version` and `docker info` work
  against `hafend`, and so do the image commands: `docker login` (private registry tested, successful Docker Hub sign-in pending),
  `docker pull` (Docker Hub and
  private registries, including `docker pull --all-tags`), `docker save`, `docker load`,
  `docker import` (a root file system tarball from a file, stdin or a URL in plain, gzip, zstd,
  xz or bzip2 format, with `--change` and `--message`), `docker commit` (also of a running
  container, with `--change`, `--message` and `--author`), `docker images` (with Docker's sizes,
  `REPOSITORY[:TAG]` patterns and the `reference`, `dangling`, `label`, `before`, `since` and
  `until` filters), `docker image inspect` (also `--platform`), `docker tag` and `docker rmi`
  (also by `REPOSITORY@DIGEST`). An `until` time without a time zone is read as UTC, not as the
  Mac's local time. The container commands work as well:
  `docker run` (also `-it` with a terminal and `-d`, and `--restart` with every restart policy),
  `docker start -a`, `docker stop`, `docker kill`, `docker restart`, `docker wait`,
  `docker pause`, `docker unpause`,
  `docker inspect`, `docker ps`, `docker rm`, `docker rename`, `docker update --restart`,
  `docker logs` (with `-f`, `--since`, `--until`, `--tail` and `-t`), `docker exec` (also `-it`,
  `-u`, `-e`, `-w`), `docker attach` with the detach keys (`ctrl-p ctrl-q`), `docker stats`
  (CPU, memory, network, block I/O and PIDs, live or with `--no-stream`) and
  `docker export`. [`docker cp`](../../reference/file-sharing/#copying-files-docker-cp) works in both directions.
  Container logs are kept in Docker's `json-file` format under `~/.hafen/containers`. `docker top` lists a
  running container's processes and takes the usual `ps` options (`aux`, `-o pid,user,args`,
  `--sort`).
  [Volumes, bind mounts and tmpfs mounts](../../reference/file-sharing/#volumes-bind-mounts-and-tmpfs)
  work too: `-v`, `--mount`, `--tmpfs`, `--volumes-from` and `docker volume create`, `ls`,
  `inspect`, `rm` and `prune`. Trusted containers can also mount
  [Hafen's Docker socket](../../reference/file-sharing/#docker-socket) at `/var/run/docker.sock`.
  `docker events` streams what happens to containers, images, volumes and networks.
- Health checks: `HEALTHCHECK` from the image, `--health-*` and `--no-healthcheck` on
  `docker run`, the `healthy`/`unhealthy` status in `docker ps` and `docker inspect`, the
  `health` filter and `health_status` events. Compose waits for this status with
  `depends_on` and `condition: service_healthy`.
- Docker Compose has partial support. Local exercises cover startup order, profiles,
  service discovery, scaling and the `watch` restart and sync actions. Full compatibility
  still requires a passing upstream Compose suite.
- Image builds: `docker build` and `docker buildx build` with
  buildx's `default` builder run on BuildKit inside the VM, and built images land in the same
  image store as pulled ones. This covers the build cache, which survives restarts on the data
  disk, `docker builder prune`, `docker buildx prune`, cancelling with Ctrl-C and the legacy
  `DOCKER_BUILDKIT=0` output. Multi-platform builds (`--platform linux/arm64,linux/amd64`) work
  when the other platforms' steps don't run there, for example through
  `FROM --platform=$BUILDPLATFORM`. `RUN` steps for amd64 need emulation, which is not
  available yet.
- [Networking](../../reference/networking/): the default `bridge` network and user-defined
  networks (`docker network create`, `ls`, `inspect`, `rm`, `prune`, `connect`, `disconnect`),
  where containers reach each other by name through the embedded DNS server; `host`, `none`
  and `container:` networks; published ports (`-p`, `-P`, TCP and UDP) reachable from the Mac
  at `localhost`, and `docker port`.
- Containers and networks survive a restart of `hafend`: the daemon keeps them in a database
  on the Mac (`~/.hafen/state/hafen.db`), so `docker ps -a` lists them even before the VM is up.
  Running containers stop with the daemon and are listed as exited afterwards; those with a
  restart policy (`always`, `unless-stopped`, `on-failure`) start again once the VM is up.
- [File sharing](../../reference/file-sharing/): `hafend` shares `/Users` with its VM over
  virtiofs and forwards file changes from the Mac as inotify events.
- [Storage](../../reference/storage/): images and containerd's data live on a sparse data disk
  that survives restarts and gives space back to the Mac when images are deleted.
- Underneath: a minimal guest kernel and root file system that `hafend` boots in a
  Virtualization.framework VM. Inside it, the init process starts containerd with youki as the
  container runtime.
- A [Moby compatibility dashboard](../../compatibility/moby/): Docker's own integration tests
  against Hafen, per API area.

## Not available yet

- An installer or Homebrew cask.
- `docker push`. The
  [compatibility dashboard](../../compatibility/moby/#tests) also lists cases where supported
  commands behave differently from Docker.
- IPv6 container networks, local domains, Kubernetes and the MCP server.

## Planned for v1.0

The v1.0 target is a drop-in replacement for Docker Desktop on the Mac: the usual `docker` and
`docker compose` commands work unchanged, with local domains under `*.hafen.test`, Kubernetes,
a GPU-rendered desktop app, and public, reproducible benchmarks. Every Hafen figure in the plan
is a target, not a measurement. The feature scope per release is in
[PLAN.md, chapter 5](https://github.com/org-cloudlei/hafen/blob/main/PLAN.md#5-feature-scope).
