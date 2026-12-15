---
title: File sharing
description: How Hafen shares Mac directories with its VM, and how file watchers see host changes.
---

Containers run in a Linux VM. For bind mounts such as `-v ~/code/app:/app` to work, the daemon
`hafend` shares Mac directories with the VM over **virtiofs**, and the VM mounts them at the
same path. Container support itself is still in progress; this page describes the sharing that
already exists.

## What is shared

By default `hafend` shares **`/Users`** (writable), mounted at `/Users` in the VM, so any path
under your home directory can be bind-mounted. Change it with:

| Option | Effect |
|---|---|
| `--share PATH` | Share `PATH` instead of `/Users` (repeatable; absolute paths only, not `/`). |
| `--share PATH:ro` | Share `PATH` read-only. |
| `--no-share` | Share nothing. |
| `--no-file-events` | Do not forward file changes into the VM (see below). |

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

Reading large files from a share is fast (over 4 GB/s on an M5 Pro). Work with many small files,
such as `npm install` into a bind-mounted project, is several times slower than on the Mac
itself, because every file operation crosses into macOS. Keep `node_modules` and build caches in
a named volume instead of the bind mount when that matters. Numbers and methodology:
[bench/fs.md](https://github.com/org-cloudlei/hafen/blob/main/bench/fs.md).
