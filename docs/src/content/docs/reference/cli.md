---
title: CLI
description: Commands of the hafen CLI that are available in Phase 0.
---

The `hafen` CLI covers everything the Docker CLI does not. In Phase 0 it has four commands.
Every command accepts the global `--json` flag and then prints machine-readable output.

| Command | Purpose | Exit codes |
|---|---|---|
| `hafen version` | Print the CLI version. | `0` |
| `hafen doctor` | Check whether this system can run Hafen (macOS version, architecture) and the [data disk](../storage/). | `0` supported, `1` not supported or the data disk is broken |
| `hafen status` | Show whether `hafend` is running, its version and Docker socket, the VM state with its CPUs and memory, containerd version and restarts, and [data disk](../storage/) usage. | `0` running, `1` not reachable |
| `hafen bench` | Benchmark container engines through their Docker Engine API. | `0` success, `1` a scenario failed, `2` usage error, `3` a requested engine is not available or no engine is reachable |
| `hafen bench compare` | Compare two benchmark runs with the statistical regression gate (Mann-Whitney U test plus effect size). Prints Markdown. | `0` no regression (warnings included), `1` regression, `2` usage error, `3` a result file is unreadable or invalid |

Until there is a release, run the CLI from a source checkout with
`cargo run -p hafen-cli -- <command>`, see [Getting started](../../start/getting-started/).

## Environment variables

| Variable | Meaning |
|---|---|
| `HAFEN_SOCKET` | Path of the daemon's gRPC socket. Default: `~/.hafen/run/hafend.sock`. |
| `HAFEN_DOCKER_SOCKET` | Path of the daemon's Docker Engine API socket (read by `hafend`). Default: `~/.hafen/run/docker.sock`. |
| `HAFEN_DATA_DISK` | The data disk file (read by `hafend` and `hafen doctor`). Default: `~/.hafen/vm/data.img`, see [Storage](../storage/). |
| `HAFEN_DATA_SIZE` | Size of the data disk (read by `hafend`). Default: `64G`. |
| `HAFEN_STATE` | Path of the daemon's state database (read by `hafend`; SQLite, with `-wal` and `-shm` files next to it). Default: `~/.hafen/state/hafen.db`. |
| `HAFEN_LOG` | Log filter, for example `HAFEN_LOG=debug`. |

The VM gets 2 CPUs and 1024 MiB of memory. `hafend --memory-mib MIB` changes the memory, for
example `--memory-mib 2048`, and `hafend --cpus COUNT` the number of virtual CPUs, for example
`--cpus 4` (for measurements; the default stays 2). `hafend` checks both against what
Virtualization.framework supports on the Mac before it starts anything else. `docker info`,
`hafen status` and `GetInfo` report the values in use.

Give the gRPC and Docker sockets separate paths in a private directory. At startup,
`hafend` replaces a stale socket only if it refuses connections. It leaves regular files,
symbolic links and active listeners alone. On shutdown, an open subscription to engine
events ends automatically, so you can stop the daemon with the desktop app still open.

## Docker Engine API

`hafend` serves the Docker Engine API on `~/.hafen/run/docker.sock`. Point the `docker` CLI or
any Docker SDK at it with `DOCKER_HOST`:

```sh
export DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock
docker version
docker info
```

For a daemon with a custom socket, `hafen status` shows its Docker endpoint.
`hafen status --json` returns the absolute path in `docker_socket` without the
`unix://` prefix. The field is `null` if the daemon is unreachable or does not report it.

To pin a container to a local image, use the repository and digest from
`docker image inspect`. Both `repository@sha256:…` and `repository:tag@sha256:…`
select the digest in that repository, even when the local image is stored by tag alone.

It supports API versions **1.44 to 1.51**; clients negotiate the version through `/_ping` and
then prefix every path with it (`/v1.51/info`). A version outside that range gets
`400 Bad Request` with a Docker-style JSON error (`{"message": "client version 1.99 is too new.
Maximum supported API version is 1.51"}`).

| Endpoint | Status |
|---|---|
| `GET`/`HEAD /_ping` | Works: `OK`, with the `Api-Version`, `Ostype` and `Docker-Experimental` headers. A BuildKit-enabled engine also advertises `Builder-Version: 2`. |
| `GET /version` | Works: Hafen version, API versions, `linux`/`arm64`, the guest kernel once the VM runs. |
| `GET /info` | Reports VM CPUs and memory, guest kernel, VM state as label `com.hafen.vm.state`, a warning while the VM is not running, and container counts. The image count is still `0`. Use `docker image ls` to list images. |
| `POST /auth` | `docker login`: checks the credentials with the registry from inside the VM (containerd's registry client, so the same network, CA bundle and `--insecure-registry` settings as pulls) and answers `Login Succeeded`; wrong credentials get `401` with Docker's message. Hafen never stores credentials: the CLI keeps them in its configuration or credential helper and sends them with every pull. |
| `POST /images/create` | `docker pull`: pulls through containerd in the VM (layers in parallel) and streams Docker's progress messages. Credentials come from the `X-Registry-Auth` header the CLI fills from its configuration and credential helpers. `docker pull --all-tags` lists the repository's tags with the registry's tag list API (paginated, same credentials and `--insecure-registry` settings, over the VM's network) and pulls them one after the other. With `fromSrc` instead of `fromImage`: `docker import`, a root file system tarball (`-` for the request body, the CLI sends a file or stdin there; otherwise a URL `hafend` downloads with the Mac's `curl`, HTTP and HTTPS only) becomes a single-layer image. gzip and zstd tarballs are stored as sent, plain, xz and bzip2 ones as gzip; containerd in the VM computes the digests and unpacks the layer. `changes` takes Moby's `--change` instructions (`CMD`, `ENTRYPOINT`, `ENV`, `EXPOSE`, `HEALTHCHECK`, `LABEL`, `ONBUILD`, `STOPSIGNAL`, `USER`, `VOLUME`, `WORKDIR`), `message` the history comment (default `Imported from …`), `platform` the image's platform (default `linux/arm64/v8`); the image ID is the last message. |
| `POST /images/load` | `docker load`: imports a `docker save` or OCI archive and prints `Loaded image: …`. An uncompressed archive can carry a multi-platform index with only a subset of its manifests, as `docker image save` writes it for a locally pulled platform. Attestations saved with the present platforms are kept; absent images and their attestations stay listed as unavailable. Each imported target still needs a complete platform and all of its layers. |
| `GET /images/get`, `GET /images/{name}/get` | `docker save`: an OCI image layout with Docker's `manifest.json`, as Docker's containerd image store writes it, so both Docker and Hafen load it. By default the archive includes each complete local platform. An image saved by ID or by digest (`busybox@sha256:…`) has no name in the archive, a repository without a tag (`docker save busybox`) saves all its tags, and `--platform` saves only that platform's manifest (an image without it fails). |
| `GET /images/json`, `GET /images/{name}/json` | `docker images`, `docker image inspect`; the image ID is the digest of the image's index or manifest, as with Docker's containerd image store. Use `--platform` to inspect one local platform. Image lists accept repository patterns and the `reference`, `dangling`, `label`, `before`, `since` and `until` filters. Sizes follow that store too: `docker images` shows the content (compressed layers) plus the unpacked layers, `docker image inspect` the content. |
| `POST /commit` | `docker commit`: the container's file system changes (not its volumes, bind or tmpfs mounts) become a new layer on top of its image's layers, computed and unpacked by containerd in the VM; an unchanged container gives an image without a new layer. A running container is paused for the commit and runs again afterwards (`--pause=false` commits it running), a paused one stays paused. `--change` takes the same instructions as `docker import`, `--message` the history comment, `--author` the author; the new image keeps its parent's history and config with the container's config on top. Emits the container's `commit` event and the image's `create` and `tag` events. |
| `POST /images/{name}/tag`, `DELETE /images/{name}` | `docker tag`, `docker rmi`, including removal by `repository@digest`. Removing a name can leave other references to the same image intact. |
| `/containers/…` | `docker create`, `start`, `stop`, `kill`, `restart`, `wait`, `inspect`, `ps`, `rm`. Containers are kept in `hafend`'s state database and survive a restart of the daemon; a container that was running when the daemon stopped is listed as exited (`255`, or the exit code of its orderly stop). A missing working directory (`--workdir`, or the image's `WORKDIR`) is created in the container's root file system when it starts, owned by root with mode 0755, as Docker does; one inside a volume or bind mount must already exist there. `--ulimit`, `--sysctl` (namespaced keys only, no `net.*` with `--network host`), `--cap-add`/`--cap-drop` (unknown capabilities are refused at create) and the masked and read-only `/proc` and `/sys` paths of `HostConfig` apply as in Docker; `--ipc` and `--pid` `container:<name>` must name an existing container at create and a running one at start. Hafen checks those references but does not yet join the other container's IPC or PID namespace. |
| `GET /containers/{id}/changes` | `docker diff`: added (`A`), changed (`C`) and deleted (`D`) paths of the container's file system against its image, computed by containerd's differ in the VM. |
| `POST /containers/{id}/attach`, `GET /containers/{id}/attach/ws` | `docker attach` and the attached part of `docker run`: a request with an `Upgrade` header takes the connection over (`101 UPGRADED`) and carries stdin and the output, multiplexed unless the container has a terminal. Without the header the output is the response body. A failed attach answers as Docker does, with the message as plain text. The WebSocket endpoint carries the same session in binary frames, with stdout and stderr in one stream. |
| `POST /containers/prune` | `docker container prune`: removes every container that is not running, with the `until` and `label` filters, and reports the reclaimed space. |
| `GET /images/{name}/history` | `docker history`: the image's history entries, newest first, with layer sizes; `platform` selects the variant of a multi-platform image. |
| `POST /containers/{id}/pause`, `POST /containers/{id}/unpause` | Freeze or resume a running task in the VM. The paused flag is visible in `docker inspect` and `docker ps`. |
| `GET /containers/{id}/top` | `docker top` lists processes with the requested `ps_args` columns and sorting. |
| `GET /containers/{id}/stats` | `docker stats` streams CPU, memory, process, network and block I/O counters. Use `--no-stream` for one reading. |
| `HEAD`, `GET`, `PUT /containers/{id}/archive` | [`docker cp`](../file-sharing/#copying-files-docker-cp) reads metadata and transfers a path as a tar archive. Read-only mounts reject writes. |
| `GET /containers/{id}/export` | `docker export`: the container's root file system as an uncompressed tar, for created, running and stopped containers, as Docker writes it (owners, modes, times, hard and symbolic links, devices, `security.capability`). Only the container's own file system is exported, never its volumes, bind mounts or the files Hafen mounts into it (`/etc/hosts`, `/etc/resolv.conf`); their mount points appear as they exist in the container. `docker export c \| docker import -` makes an image of it. A dead container or one being removed cannot be exported (`409`); `docker rm` waits until a running export ended. |
| `POST /build`, `/grpc`, `/session` | `docker build` and `docker buildx build` use the default builder. BuildKit runs on demand in the VM and shares the engine’s image store. |
| `POST /build/cancel`, `POST /build/prune` | Cancel a build or prune the build cache. Other builds can reuse the cache after a VM restart when using the persistent data disk. |
| `GET /events` | `docker events`: container events (`create`, `attach`, `start`, `resize`, `kill`, `die`, `oom`, `stop`, `restart`, `pause`, `unpause`, `top`, `commit`, `rename`, `update`, `destroy`, `export`, `exec_create`, `exec_start`, `exec_die`, `health_status`, `prune`), image events (`create`, `pull`, `load`, `save`, `import`, `tag`, `untag`, `delete`), volume events (`create`, `mount`, `unmount`, `destroy`, `prune`) and network events (`create`, `connect`, `disconnect`, `destroy`, `prune`), with `--since`, `--until` and the filters `type`, `event`, `container`, `image`, `volume`, `network`, `label` and `scope`. As in Docker, a container connects to its networks and mounts its volumes when it starts and disconnects and unmounts them when it stops. The daemon keeps the last 256 events for `--since`; events are not kept across restarts. |
| Unsupported routes | Return `404` with `{"message": "page not found"}`. |

### Building images

Run the following from a project with a Dockerfile. The command selects Hafen for
this invocation and leaves Docker contexts and the selected builder unchanged.

```sh
env -u DOCKER_CONTEXT DOCKER_HOST="unix://$HOME/.hafen/run/docker.sock" \
  docker buildx build --builder default --load --tag hafen-demo:dev .
```

Hafen can export an index for `linux/arm64,linux/amd64` when executable stages
run on the build platform, for example with `FROM --platform=$BUILDPLATFORM`.
Running amd64 binaries in a build step still needs emulation. With an uploaded
body context, `POST /build` uses its own session. The client's SSH agent and
secret mounts are unavailable on that path. The endpoint ignores `X-Registry-Config`
and rejects `remote=upload-request`. See the [integration results](../../compatibility/mac-results/).

### Registries

`hafend` reaches registries over HTTPS. For a registry that only speaks HTTP, start it with
`--insecure-registry <host:port>` (repeatable, or comma-separated in `HAFEN_INSECURE_REGISTRIES`),
as `dockerd`'s option of the same name. From the VM, the Mac is `192.168.64.1`.

Options of `hafen bench` and `hafen bench compare` are listed in [Benchmark methodology](../../benchmarks/methodology/).
