---
title: File sharing
description: How Hafen shares Mac directories with its VM, and how file watchers see host changes.
---

Containers run in a Linux VM. For bind mounts such as `-v ~/code/app:/app` to work, the daemon
`hafend` shares Mac directories with the VM over **virtiofs**, and the VM mounts them at the
same path. This page describes the sharing, bind mounts and volumes.

## What is shared

By default `hafend` shares **`/Users`** (writable), mounted at `/Users` in the VM, so any path
under your home directory can be bind-mounted. Change it with:

| Option | Effect |
|---|---|
| `--share PATH` | Share `PATH` instead of `/Users` (repeatable; absolute paths only, not `/`). A directory below `/Users` (such as `~/code`) works on its own; paths outside `/Users` that do not exist in the VM (`/opt/data`, `/Volumes/…`) cannot be shared yet. |
| `--share PATH:ro` | Share `PATH` read-only. |
| `--no-share` | Share nothing. |
| `--no-file-events` | Do not forward file changes into the VM (see below). |
| `--share-read-ahead-kb KIB` | How far the VM reads ahead of a sequential reader in a share (default 512; `0` keeps the Linux default of 128). It does not change what is cached or for how long. |

## Volumes, bind mounts and tmpfs

The `docker` CLI's mount options work as with Docker:

- **Bind mounts** (`-v /path:/in/container[:ro]`, `--mount type=bind,…`) of a Mac path work if
  the path is inside a shared directory (by default anything under `/Users`). The path is
  resolved on the Mac first, so symbolic links work as long as they point into a share; the
  container sees the files live, and writes land on the Mac. `-v` creates a missing directory,
  `--mount type=bind` refuses a missing source as Docker does. A path outside every share (for
  example `/opt/data`) fails with `Mounts denied: the path … is not
  shared from the host`; share it by starting `hafend` with `--share PATH` (shares are fixed
  while the VM runs). Relative paths (`-v ./src:/src`) are resolved by the `docker` CLI.
- **Named volumes** (`-v data:/data`, `docker volume create`) live inside the VM, not on the
  Mac, and are created on first use. They are stored on the VM's data disk, so they keep their
  content when containers are removed and when `hafend` or the VM restarts (not with
  `hafend --no-data-disk`, which keeps them in memory). An empty volume gets the image's files
  at its mount path on first use (`nocopy` turns that off). `docker volume rm` refuses a volume
  a container still uses.
- **Volume subpaths** (`--mount type=volume,src=data,dst=/app,volume-subpath=conf`) mount a
  file or directory inside a volume. The VM resolves the subpath when the container starts:
  symbolic links are followed only while they stay inside the volume, so a subpath that leads
  out of it fails with `path concatenation escapes the base directory` and a missing one with
  `cannot access path …`, as with Docker. Unlike Docker, an absolute link inside the volume is
  refused even if it points back into it. `docker cp` resolves the subpath the same way. A
  VM image older than this feature cannot resolve subpaths, so starting such a container and
  `docker cp` into or out of it are refused until the VM is updated. Containers created with a
  subpath by an older Hafen must be created again. Subpaths are not supported for volumes with
  driver options (`--opt type=…`).
- **Anonymous volumes** come from `VOLUME` in the image and `-v /path`. `docker rm -v` and
  `docker run --rm` remove them with the container; `docker volume prune` removes unused ones
  (`--all` also unused named volumes).
- Nothing can be mounted inside `/proc` but the files that `lxcfs` emulates
  (`/proc/cpuinfo`, `/proc/meminfo`, …), and nothing on `/proc` itself; such a container fails
  to start, as with Docker (runc's check). The check also applies when a symbolic link in the
  image leads the mount target into `/proc`.
- **tmpfs mounts** (`--tmpfs /run:size=64m`, `--mount type=tmpfs,tmpfs-size=…,tmpfs-mode=…`) are
  memory-backed and gone when the container stops.
- `--volumes-from` copies another container's binds and volumes, optionally read-only.

Only the `local` volume driver exists. Its options work for `type=tmpfs` and for bind mounts of
shared Mac paths (`--opt type=none --opt o=bind --opt device=/Users/…`); the file system is
mounted for each container that uses the volume, so a `tmpfs` volume is not shared between
containers. Volumes are not shown in Finder yet.

If Hafen shuts down while a `docker run --rm` container is running, cleanup can finish on the
next boot. Once containerd confirms that the container has stopped, Hafen frees its name and
removes its unused anonymous volumes. Named volumes, bind-mounted files and containers that
were created but never started are kept. If containerd has no record of the container on the
current data disk, Hafen leaves it in place.

## Copying files (`docker cp`)

`docker cp` copies files from and into containers, running or stopped, as with Docker:

```sh
docker cp web:/etc/nginx/nginx.conf ./nginx.conf
docker cp ./site/. web:/usr/share/nginx/html
docker cp -a ./data web:/srv           # owned by the container's USER
```

The container's files live inside the VM, so the VM does the copying and streams the archive
to the Mac and back without buffering it. It sees what the container sees: its root file
system plus its named and anonymous volumes, bind mounts of shared Mac paths and the files
`/etc/hosts`, `/etc/hostname` and `/etc/resolv.conf`. Paths and symbolic links are resolved
inside the container, never in the VM; archive entries that would leave the target directory
are refused. Copying into a read-only volume or into the root file system of a container
started with `--read-only` fails with Docker's messages. Without `-a`, copied files keep the owners the archive
carries; `docker cp -a` gives them the user and group of the container's `USER` instead, looked
up in its `/etc/passwd` and `/etc/group`.

Not seen by `docker cp`, as with Docker: tmpfs mounts (`--tmpfs`; copying writes below them, into
the root file system). Also not seen: volumes of the `local` driver with a file system of their
own (`--opt type=tmpfs`). Uploads may be plain or gzip, bzip2 or xz compressed tars; zstd is
refused (the `docker` CLI sends plain tars).

## Docker socket

Mount Hafen's Docker API socket to let a trusted container manage the same engine as the Mac
client. Both source paths below work with either bind syntax, even with `hafend --no-share`.
Hafen uses a socket inside the VM and ignores any Mac symlink at `/var/run/docker.sock`.

```sh
docker run --rm -v /var/run/docker.sock:/var/run/docker.sock docker:cli docker ps
docker run --rm --mount type=bind,source=/run/docker.sock,target=/var/run/docker.sock docker:cli docker ps
```

The socket is owned by root with mode `0660`. **Mounting it grants full control of Hafen**,
including the ability to start containers and mount shared Mac files. A read-only bind still
allows API calls that change state.

## File watchers

The Mac does not raise Linux inotify events for changes it makes itself, so tools that watch
files inside a container (webpack, Vite, nodemon, `tsc --watch`, …) would never notice that you
saved a file in your editor. `hafend` watches the shared directories with macOS `FSEvents` and
forwards the changed paths into the VM, where each one raises an inotify event:

- A changed or new file raises **`IN_ATTRIB`** on that file (not `IN_MODIFY` or `IN_CREATE`).
  Watchers react to any event on a path, so this triggers a rebuild like a local change does.
- A deleted file raises `IN_ATTRIB` on its closest existing parent directory.
- Changes arrive in batches about 50 ms apart; bursts (a `git checkout`) collapse into their
  parent directories.
- Read-only shares and symbolic links get no events.
- `~/Library` and `~/.Trash` are not watched.

## Performance

Reading large files from a share is fast: about 7 GB/s on an M5 Pro with the default
read-ahead window (4.8 GB/s with the Linux default, `--share-read-ahead-kb 0`). The VM still
reads a file from the Mac again each time it is opened, so a second read is not faster. Work with many small files
is several times slower than on the Mac itself, because every file operation crosses into
macOS: a real `npm ci` (394 packages, about 11 700 files) took **7.8 s with `node_modules` on
the bind mount against 1.6 s on the Mac** (5×; median of 10 on a busy M5 Pro, December 2026).

Where that matters, keep `node_modules` in a named volume and bind-mount only the project:

```sh
docker volume create app_modules
docker run --rm -v "$PWD:/app" -v app_modules:/app/node_modules -w /app node:26 npm ci
```

Measured the same way, this took **2.2 s (1.4× the Mac)**. Both figures come from
`bench/npm-install.sh`: `node:26.15.0-bookworm-slim` against the same Node and npm on the Mac,
`npm ci --offline --ignore-scripts` from a warm npm cache (a volume at `/root/.npm` in the
container), no network; downloads would add to both sides.

With the volume, the packages live in the VM, not in your project directory on the Mac: tools
that run on the Mac (your editor's TypeScript server, `node_modules/.bin` scripts) do not see
them, and the volume has to be removed separately (`docker volume rm app_modules`). Build caches
can be kept in a volume the same way. Numbers and methodology:
[bench/fs.md](https://github.com/org-cloudlei/hafen/blob/main/bench/fs.md).
