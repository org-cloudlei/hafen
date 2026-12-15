---
title: Project status
description: What Hafen can do today and what is planned for v1.0.
---

Hafen is in **Phase 0 (Foundation)**: workspace, CI and tooling are in place, and work on the
engine and desktop app is starting. The authoritative plan, with scope, architecture, goals and
roadmap, is [PLAN.md](https://github.com/org-cloudlei/hafen/blob/main/PLAN.md).

## Works today

- Building Hafen from source on an Apple Silicon Mac.
- `hafen doctor`: checks whether the system is supported.
- `hafen status`: queries the `hafend` daemon over its gRPC API.
- `hafen bench`: benchmarks installed container engines through their Docker API.
- The Docker Engine API on `~/.hafen/run/docker.sock`: `docker version` and `docker info` work
  against `hafend`, and so do the image commands: `docker pull` (Docker Hub and private
  registries, with credentials already in the Docker CLI's configuration or its credential
  helpers), `docker load`, `docker images`,
  `docker image inspect`, `docker tag` and `docker rmi`. The container endpoints (create, start,
  stop, kill, restart, wait, inspect, list, remove) are there too; their output cannot be
  attached yet.
- [File sharing](../../reference/file-sharing/): `hafend` shares `/Users` with its VM over
  virtiofs and forwards file changes from the Mac as inotify events.
- Underneath: a minimal guest kernel and root file system that `hafend` boots in a
  Virtualization.framework VM. Inside it, the init process starts containerd with youki as the
  container runtime; so far only a development self-test runs containers there.

## Not available yet

- An installer or Homebrew cask.
- The rest of the Docker Engine API: logs, attach, exec, networks, volumes, `docker login`,
  `docker push`, `docker save`.
- Networking, local domains, Kubernetes, the desktop app and the MCP server.

## Planned for v1.0

The v1.0 target is a drop-in replacement for Docker Desktop on the Mac: the usual `docker` and
`docker compose` commands work unchanged, with local domains under `*.hafen.test`, Kubernetes,
a GPU-rendered desktop app, and public, reproducible benchmarks. Every Hafen figure in the plan
is a target, not a measurement. The feature scope per release is in
[PLAN.md, chapter 5](https://github.com/org-cloudlei/hafen/blob/main/PLAN.md#5-feature-scope).
