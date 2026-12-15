# Moby integration tests

Docker's own integration tests ([moby/moby](https://github.com/moby/moby) `integration/` and
`integration-cli/`, Apache-2.0) run against Hafen's Docker Engine API. Results feed the public
compatibility dashboard (`docs/src/content/docs/compatibility/moby.mdx`, PLAN.md chapter 12;
targets in chapter 15: over 90 % in Phase 2, over 98 % for v1.0).

| Path | Contents |
|---|---|
| `suite.txt` | The curated list: packages, suites, area rules and exclusions with reasons |
| `proxy/` | `moby-proxy`: loopback TCP → engine forwarder with setup-endpoint stubs (Go, stdlib only) |
| `../../xtask/src/moby/` | The harness: fetch, build, preflight, image preload, run, parse, report |
| `../../docs/src/data/moby/` | Published results the dashboard renders |

## Running it (on the Mac, with `hafend`)

Needs `go` (any version ≥ 1.21; it fetches the pinned toolchain) and `jq` (`brew bundle`), plus a
second Linux engine for the test runner container (OrbStack, Docker Desktop, Colima, …) that the
`docker` CLI reaches by default.

```sh
cargo xtask sign && target/debug/hafend &     # the engine under test
cargo xtask moby run                          # all curated tests, ~1 h
cargo xtask moby run --area exec              # one area
cargo xtask moby run --filter TestExecAPI     # tests whose name contains the text
cargo xtask moby run --publish                # also update the dashboard data, then commit it
cargo xtask moby list                         # the selection, without an engine
```

Results land in `target/moby/runs/<date>/`: `results.json`, `summary.md` (also printed), one
Go test log per test binary run, `stubbed.txt` and `frozen-images.log`. The exit code is 0 when
the run completed, whatever the tests did; it is non-zero only when the harness itself failed
(engine unreachable, build error, stale `suite.txt`).

**Use an engine without data you care about:** the suite removes what its tests create, and
its prune tests remove unused images, volumes and networks.

`--docker-host` (or `DOCKER_HOST`) points the suite at any other engine, e.g.
`--docker-host unix:///var/run/docker.sock`. `--publish-reference` stores a run of a reference
engine as `reference.json`; the dashboard shows it next to Hafen's numbers.

**Publishing:** run `cargo xtask moby run --publish` from a clean checkout of `main` (the commit is
recorded; a dirty tree is marked `-dirty`), then commit `docs/src/data/moby/latest.json` and the
new line in `history.jsonl` (`test(moby): results of <date>`). The docs workflow deploys the page.
CI cannot do this itself: hosted runners have no nested virtualization, so `hafend` cannot boot
its VM there. The nightly workflow (`.github/workflows/moby.yml`) checks the harness and the
dashboard instead.

## How it works

1. **Pinned source.** `xtask/src/moby/mod.rs` pins the Moby release (tag and commit, verified
   after the fetch), its Go toolchain (`GOTOOLCHAIN`), the static Docker CLI for integration-cli
   (SHA-256 per architecture), the frozen images (digests from Moby's Dockerfile) and the runner
   image. Moby v28.5.x is the last release line with API 1.51, the newest version
   `hafen_api_docker::version::MAX_VERSION` serves; raise them together.
2. **Linux test binaries.** Moby's test packages only compile for Linux (they import daemon
   packages), so `go test -c` builds `linux/<host arch>` binaries into `target/moby/bin/`. On
   Linux they run directly (`--runner native`). On a Mac they run in a container of another Linux
   engine (`--runner docker`), with the Moby tree and the binaries bind-mounted; that container
   reaches the engine under test at `host.docker.internal` through `moby-proxy` on 127.0.0.1
   (Linux uses `--network host`; `--runner-gateway` overrides the host name).
3. **Remote-engine mode.** The tests get `DOCKER_REMOTE_DAEMON=1`, so Moby skips what needs a
   daemon on the test machine (its files, its network namespace, starting extra daemons).
   `TEST_INTEGRATION_USE_SNAPSHOTTER=1` is set for engines with containerd's image store (Hafen
   always; others when `/info` says so; `--snapshotter` overrides).
4. **Selection.** `suite.txt` is checked against the tests found in the source (`list` fails on
   entries that match nothing, e.g. after a Moby update). Each package runs with an explicit
   `-test.run` list; integration-cli runs once per suite and reports suite methods as tests.
5. **Results.** `-test.v` output is parsed into pass/fail/skip per test, with the skip reason or
   the end of the failure output. A test binary that dies mid-test (panic, timeout) fails the
   running test; one that dies before any test (e.g. `TestMain` cannot reach the engine) marks
   its tests `blocked`. Each test gets an area from `suite.txt`.

## What the suite's setup needs from the engine

Before any test, `TestMain` and the per-test `ProtectAll`/`Clean` call:

| Endpoint | Used for | If missing (404 "page not found") |
|---|---|---|
| `GET /_ping`, `/version`, `/info` | client negotiation, environment | **blocked**: no test runs |
| `GET /containers/json?all=1` | protect and clean up containers | **blocked** |
| `GET /images/json`, `GET /images/{name}/json` | protect images, frozen-image check | **blocked** |
| `POST /images/load` | load the frozen images | **blocked** |
| `GET /networks` | protect and clean up networks | stubbed with `[]` |
| `GET /volumes` | protect and clean up volumes | stubbed with `{"Volumes":[]}` |
| `GET /plugins` | protect and clean up plugins (501 is fine too) | stubbed with `[]` |

The harness checks these first (preflight). Missing required endpoints end the run early with
every selected test `blocked` and the summary line "setup blocked by missing endpoint …" instead
of a crash. Stubbable ones are answered by `moby-proxy` with an empty list, **only** while the
engine answers that route with Docker's "page not found" (an unknown route, not a missing object),
so the stub switches itself off once Hafen serves the endpoint. Stubbed endpoints are listed in
the results and on the dashboard; `--no-stub` reports them as blocking instead.

As of #134, Hafen serves the system, container, exec/attach/logs, image and volume endpoints;
networks (#42) and plugins are not served yet, so those two are stubbed. Tests of those areas
still talk to Hafen and fail where an endpoint is missing.

The frozen images (`busybox:latest`, `busybox:glibc`, `debian:bookworm-slim`,
`hello-world:frozen`, `hello-world:amd64`, `hello-world:arm64`) are downloaded with Moby's own
`contrib/download-frozen-image-v2.sh` for the engine's architecture and loaded with
`POST /images/load` when the engine lacks them, so the suite never pulls them itself.

## Curating

- Exclude only what is out of Hafen's scope (Swarm, plugins, checkpoint, Windows), needs
  infrastructure the setup cannot provide (Docker Hub accounts, a local registry), or is broken
  in any remote-engine setup (tests that start their own `dockerd` without skipping for remote
  engines; the reference run on Docker shows them). Every `skip` needs a reason; the dashboard
  lists them.
- Tests of image builds themselves (the Build suite, `TestBuildAPI*`) are excluded until BuildKit
  integration starts; they will get their own area. About 55 other tests build an image as a
  fixture (`buildImage`, `build.Do`); they stay in and fail until Hafen can build, because
  builds are v1.0 scope (PLAN.md 5.1) and leaving them out would inflate the pass rate.
- Moby's CI runs integration-cli with docker CLI 18.06.3-ce (`DOCKERCLI_INTEGRATION_VERSION`),
  which speaks API 1.38, below Hafen's minimum (1.44). The harness uses CLI 28.5.2 instead;
  tests that assert the old CLI's messages are excluded with that reason.
- `cargo xtask moby list` must stay green: CI runs it nightly.

## Updating Moby

Change `MOBY_TAG`/`MOBY_COMMIT`, `GO_VERSION` (from the release's Dockerfile), the Docker CLI
version and hashes, and the frozen-image digests in `xtask/src/moby/mod.rs`; run
`cargo xtask moby list` and fix `suite.txt`; run the suite against Docker for a new
`reference.json` and against Hafen.
