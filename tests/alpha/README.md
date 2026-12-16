# Internal alpha runbook (#49)

The Phase 1 exit test (PLAN.md chapter 15): the team uses Hafen for a week and triages what it
finds. This runbook holds one command that checks a daily workload end to end through the real
`docker` CLI, what to record each day, and how to triage problems. This checks the engine.
Run `cargo xtask dev` separately to use the desktop app. The automated exercise does not
count as a week of team use.

## One-time setup

You need an Apple Silicon Mac with macOS 14 or later, the development tools from the root
`README.md` (`brew bundle`), and:

- **A `docker` CLI** on `PATH`. Any recent one works (Docker Desktop's, OrbStack's, or
  `brew install docker` for the CLI alone). No other engine has to run.
- **The guest files** in `~/.hafen/vm`: `cargo xtask install-vm` builds the kernel, root file
  system and data disk template (needs a Docker engine for the build, once). You can also pass
  files someone else built with `--kernel`, `--rootfs` and `--data-template`.
- **The checkout under `/Users`**: bind mounts only work for paths in `hafend`'s default share.

## The daily smoke exercise

With guest files installed in `~/.hafen/vm`, run `tests/alpha/smoke.sh`. To use the build
from `cargo xtask dev` without installing any guest files, run this from the checkout.

```sh
tests/alpha/smoke.sh --kernel "$PWD/target/kernel/Image" \
  --rootfs "$PWD/target/rootfs/rootfs.erofs" --data-template "$PWD/target/rootfs/data.ext4"
```

It builds and signs `hafend` (`cargo xtask sign`), starts a private daemon with its VM, runs the
workload below through `docker`, restarts the daemon, checks what survived, cleans up and stops.
About 30 s plus the build. Exit code `0` means every step passed, `1` a step failed, `2` a setup
problem (missing files, wrong host, build failure). `--help` lists the options.

| Step | Checks |
|---|---|
| `boot` | `hafend` starts, the VM runs and containerd answers |
| `api` | the CLI talks to Hafen (`docker version`, `docker info`), not to another engine |
| `pull` | `docker pull busybox` from Docker Hub, right after boot |
| `run` | `docker run --rm … echo` prints its output |
| `network` | `docker network create` |
| `port` | a web server with `-p 127.0.0.1::80` serves a bind-mounted page to `curl` on the Mac |
| `dns` | a second container reaches it by name on the user network |
| `bind_write` | a container writes into a bind mount; the Mac sees the file |
| `volume` | data written to a named volume is read by another container |
| `exec` | `docker exec` in the running server |
| `logs` | `docker wait` and `docker logs` of a finished container |
| `export` | `docker export` of a finished container lists its file but not its volume's; `docker export \| docker import -` gives an image that runs |
| `egress` | a container fetches a page from the internet (skip with `--no-egress`) |
| `restart` | `hafend` stops in order (sockets removed) and starts again |
| `recovery` | after the restart: containers listed, the `unless-stopped` server running again and serving on its port, volume and log content kept |
| `cleanup` | `docker rm`, `network rm`, `volume rm`, `rmi`; then nothing is left |
| `stop` | `hafend` stops, its sockets are gone |

### What it touches, and what not

- The daemon runs with its own sockets, state database, containers directory, data disk (a
  fresh clone of the template, sparse, 8 GiB) and console log in a new `/tmp/hfa.XXXXXX`
  directory, removed at the end, also after a failure or Ctrl-C. Your `~/.hafen` state and
  `~/.hafen/vm/data.img` are never opened.
- The `docker` CLI gets `DOCKER_HOST` and a private `DOCKER_CONFIG` with a placeholder auth entry for the script only: your
  docker contexts, `~/.docker/config.json`, credential helpers and other engines are neither read
  nor changed. Do not run `docker context use` for Hafen.
- Kept in the checkout (`target/alpha/`, ignored by git): `history.jsonl` (one summary line per
  run), `runs/<UTC time>/summary.json`, the logs of failed runs, and `mac-address`, so repeated
  runs get the same DHCP lease from macOS instead of a new one each time. The bind mount
  directory under `runs/` is removed at the end.
- Network: Docker Hub (`busybox`) and, for `egress`, `deb.debian.org`. Nothing else, and no
  telemetry.

### Output

Progress goes to stderr, one JSON line to stdout (also in `summary.json` and `history.jsonl`):

```json
{"date":"20261215T195226Z","commit":"c9f7d96","macos":"27.2.1","docker_cli":"29.8.2",
 "image":"busybox:1.37.0","result":"pass","failed_step":null,
 "steps":[{"name":"boot","ok":true,"ms":415},{"name":"api","ok":true,"ms":58}, …]}
```

A failed run prints the failing command's output and keeps `failure.txt`, `hafend-1.log` (and
`hafend-2.log` after the restart) and the guest's `console.log` in its run directory.
`--keep-logs` keeps the logs of a passing run too.

## Daily use

Use Hafen for your real container work for at least part of each alpha day, against a daemon you
start yourself (see the root `README.md`), with `DOCKER_HOST` set in that shell only:

```sh
export DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock
```

Good daily checks are the things you normally do: run a database or service with a published
port, a dev server on a bind-mounted project with a file watcher, `docker logs -f`, `docker exec
-it`, restarting the daemon or the Mac in between. Try `docker build`, `docker stats --no-stream`, `docker cp` and the
[Compose exercises](../compose/README.md) with disposable projects. Record any differences
from Docker. Known gaps include `docker push`, running amd64 code, IPv6 and
`*.hafen.test` domains ([project status](../../docs/src/content/docs/start/status.md)).

## Recording a day

Post one comment per person per day on #49:

```text
Day <n> (<YYYY-MM-DD>), main <commit>
- smoke: pass | fail at <step>  (the summary line from target/alpha/history.jsonl)
- real use: <what you ran, roughly how long>
- issues: #… (or "none")
```

Only record what really happened; a day without real use is recorded as such, not filled in
later.

**The week counts** (#49 "Team uses Hafen daily for a week") when, for 7 consecutive days, every
participant has a comment for each day with a smoke run on that day's `main` and some real use.
A failing smoke run does not void the day if its failure has an issue. **Feedback is triaged**
when every issue from the week has a priority and a milestone (or is closed as a duplicate or
not planned) and no P0 is open.

## Triage

File one issue per problem, link #49, and attach the run directory's `summary.json`,
`failure.txt`, `hafend-*.log` and `console.log` (they contain paths and container output, no
credentials; check before posting anything from real projects).

| Failing step | Look at first |
|---|---|
| `boot` | `hafend-1.log`: unsigned binary (entitlement error), missing kernel/rootfs, `vm_state` failed; `console.log` for the guest |
| `api` | another engine answered: `DOCKER_HOST` overridden, or a stale socket |
| `pull`, `egress` | guest network: `network configured` in `console.log`, DNS errors in `failure.txt`; your own network or proxy |
| `port`, `dns`, `network` | container networking (#42): `hafend` log around `publish`, `forward` |
| `bind_write`, `volume` | shares and volumes (#41): `share mounted` in `console.log`, `Mounts denied` |
| `exec`, `logs`, `run` | containers and streams (#38, #39) |
| `export` | `docker export` (#55): `export` lines in `hafend-1.log` and `console.log`; a guest older than the daemon (`cargo xtask install-vm`) |
| `restart`, `recovery`, `stop` | state database, reconciliation and restart policies (#120): `start at boot failed`, `containers reconciled` in `hafend-2.log` |
| `cleanup` | something was left behind: which object, and whether `docker rm -f` reports an error |

Priorities: **P0** data loss, or Hafen unusable for daily work; **P1** a smoke step or a common
command fails reproducibly; **P2** intermittent failures or workarounds exist; **P3** cosmetic.
A failure that does not repeat on a second run is still filed, as P2 with both summary lines.

## Removal

Nothing outside the checkout and `/tmp` is created by the smoke exercise:

```sh
rm -rf target/alpha
```

If a run was killed hard (`kill -9`, power loss), its daemon may still run: check with
`pgrep -fl /tmp/hfa.`, stop it with `kill <pid>`, then remove that `/tmp/hfa.XXXXXX` directory.
A daemon you started yourself for daily use is stopped with Ctrl-C; its data is in `~/.hafen`
(see the root `README.md`), separate from every other engine.
