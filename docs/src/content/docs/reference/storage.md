---
title: Storage
description: Where Hafen keeps images and containers, how large the data disk is, and how to check it.
---

Images, their unpacked layers and containerd's containers live on one **data disk**: the file
`~/.hafen/vm/data.img` on the Mac, mounted on `/var/lib` in the VM. It survives restarts of
`hafend` and of the VM. (Docker's own container records, such as names, are still kept in
`hafend`'s memory and are lost when it restarts; that follows with persistent daemon state.)

## How large it is

The disk is a **sparse** file: it has a fixed size (64 GiB by default), but takes only what the
VM has written. When you delete images or containers, the VM discards the freed blocks right away
and the file shrinks again on the Mac. Nothing runs on a timer for it.

| Option of `hafend` | Meaning |
|---|---|
| `--data-size <SIZE>` | Size of the disk, e.g. `64G` (default), `128G`, `1T`. A larger size grows an existing disk at the next start; a smaller one is ignored, a disk is never shrunk. Also `HAFEN_DATA_SIZE`. |
| `--data-disk <PATH>` | Another disk file. Default: `~/.hafen/vm/data.img`. Also `HAFEN_DATA_DISK`. |
| `--no-data-disk` | No disk: container data lives in the VM's memory and is lost when the VM stops. |

## How it is created

On its first start, `hafend` copies an empty, preformatted ext4 template
(`~/.hafen/vm/data.ext4`, installed with the VM's other files) to `data.img`. On APFS that copy
is a clone and takes no time or space. The VM then grows the file system to the size of the disk.

Hafen **never replaces or reformats** an existing disk. If `data.img` is not an ext4 file
system, or the VM cannot mount it, Hafen runs with container data in memory and reports why; to
start over with an empty disk, move the file away (or delete it) while `hafend` is stopped.

## Checking it

```sh
cargo run -p hafen-cli -- status   # Data: mounted, 1.2 GiB of 62.9 GiB used (… 1.3 GiB on disk)
cargo run -p hafen-cli -- doctor   # checks data.img and the template without the daemon
```

`hafen status --json` reports the disk under `data_disk` (state, file, size on the Mac, size and
usage in the VM). `hafen doctor` exits with `1` if the disk is broken.
