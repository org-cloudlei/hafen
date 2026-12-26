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
   (Linux uses `--network host`, `--runner-gateway` overrides the host name). On a Mac the
   build also puts a Linux copy of `moby-proxy` in the runner's binary directory for the
   connection to the host. Run `cargo xtask moby build` once before reusing `--no-build`
   after a proxy change.
3. **Remote-engine mode.** The tests get `DOCKER_REMOTE_DAEMON=1`, so Moby skips what needs a
   daemon on the test machine (its files, its network namespace, starting extra daemons).
   `TEST_INTEGRATION_USE_SNAPSHOTTER=1` is set for engines with containerd's image store (Hafen
   always; others when `/info` says so; `--snapshotter` overrides).
4. **Selection.** `suite.txt` is checked against the tests found in the source (`list` fails on
   entries that match nothing, e.g. after a Moby update). Each package runs with an explicit
   `-test.run` list; integration-cli runs once per suite and reports suite methods as tests.
5. **Results.** `-test.v` output is parsed into pass/fail/skip per test, with the skip reason or
   the end of the failure output. Each test gets an area from `suite.txt`. Every selected test
   gets exactly one result, even when a test binary dies (see below), so the totals always add
   up to the selection `cargo xtask moby list` shows for the same `--area`/`--filter`.

### Half-closes on the Mac

The Docker CLI can close stdin before reading the output of an attached container. On OrbStack
the connection through `host.docker.internal` can then reset with output still in flight. A
plain TCP transfer of 4,096,000 bytes to a slow reader reproduced this even without an engine
(#55). The Mac runner therefore connects the Linux test binary to a loopback listener. Between
that listener and the Mac, the proxy encodes the request stream in chunks. The last, empty chunk
signals EOF while the TCP connection stays open for the response. The Mac restores the original
byte stream and half-close on a loopback connection to the regular proxy. The response bytes
pass through unchanged.

Run `go test -race ./...` in `tests/moby/proxy` to check the bridge and the attach tunnel.
On the Mac, `cargo xtask moby run --filter SlowStdoutConsumer` exercises both `docker run`
and `docker logs --follow` with Moby's slow reader. Check each test's result in the report.

## Reading the results

| Status | Meaning |
|---|---|
| `pass` | The test passed. |
| `fail` | The test failed, or the test binary died while it ran (panic, `-test.timeout`, a stopped runner container). The message ends with "(no result: the test binary exited during this test)" in the second case; a panic printed right after the test's `--- FAIL` line ("(the test binary exited after this test)") is kept with that test. |
| `skip` | The test skipped itself (remote engine, missing feature, platform); the message is Moby's reason. Skips do not count against the pass rate. Tests excluded in `suite.txt` are not selected at all and appear only in the exclusion list. |
| `blocked` | The test never ran: the engine lacks a setup endpoint (summary line "setup blocked by missing endpoint …"), `TestMain` failed before any test ("test setup failed before any test ran"), or it was still waiting when its test binary died too often ("not run: …"). Blocked tests count against the pass rate. |

**When a test binary dies mid-run** (a Go panic in a test or one of its goroutines, the per-run
`--timeout`, a killed runner), Go stops the whole package: the tests after it would otherwise
have no result. The harness records what finished, fails the tests that had started, and starts
the binary again (a fresh `TestMain`, a new log `<binary>-<n>.<restart>.log`) with only the tests
that had not started yet. Tests that started, including the one that crashed or hung, are never
run again. Each invocation restarts at most 5 times (`MAX_RESTARTS` in `xtask/src/moby/mod.rs`);
a restart whose setup fails, or a binary that dies before starting another test, ends it, and
the tests left over are `blocked` with the reason. A hang costs up to `--timeout` (default 60m)
before Go reports it as a timeout.

To look into a `fail`, open the test binary's log in the run directory: the result message holds
only the last lines. A crash shows up as a `panic:` in the message of the test that caused it;
fix that first, since it also shortened the run of every test after it.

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

Hafen serves the system, container, exec/attach/logs, image, volume and network endpoints
(networks since #42), so of these only `GET /plugins` is still stubbed (plugins are out of
scope). Tests of the plugin area still talk to Hafen and fail where an endpoint is missing.

The frozen images (`busybox:latest`, `busybox:glibc`, `debian:bookworm-slim`,
`hello-world:frozen`, `arm32v7/hello-world:latest`, `hello-world:amd64`, `hello-world:arm64`)
are downloaded with Moby's own
`contrib/download-frozen-image-v2.sh` for the engine's architecture and loaded with
`POST /images/load` when the engine lacks them at the start. Before every test binary the
harness checks them again and reloads an image that is missing or whose name points at another
image than at the start; `frozen-restored.txt` in the run directory names the binary about to
run, the image and `missing` or `moved`, so the binary before it is where the image was lost.
Moby's CI gets the same effect from `/docker-frozen-images`, which the suite's `TestMain` loads
from. Without that directory `TestMain` pulls the pinned digest, tags it and removes the
reference it pulled, and an engine with the containerd image store (Moby's included) removes
the new tag with it: every later test then pulls `busybox:latest` itself and fails wherever it
reads the command output.

If an image disappears within a binary, a later CLI command may still try pulling it again.
Capture the first missing reference and the command output before attributing downstream
failures to the CLI.
The [Mac comparison](../../docs/src/content/docs/compatibility/mac-results.mdx) records
an example involving `busybox:latest`.

The pinned CLI 28.5.2 sends `POST /containers/prune` without a filter when
`TestDockerCLIPruneSuite/TestPruneContainerLabel` supplies only `pruneFilters` in
`config.json`. The first assertion after that prune also fails on the Docker reference
engine. Keep the case in the suite. To check the engine's label filtering separately,
use an explicit `--filter label=foobar` on a disposable daemon.

## Container lifecycle tests that still fail by design

These tests of the container area stay in the suite and are expected to fail for a known reason
(#38); they are not engine bugs of create, start, stop, rm, inspect, ps or wait:

- Older API versions, below Hafen's floor of 1.44: `TestInspectAPIContainerResponse` and
  `TestInspectAPIContainerVolumeDriver` (1.24/1.25), `TestRunRmPre125Api`, `TestIpcModeOlderClient`
  (1.39) and the API 1.43 case of `TestCreateWithMultipleEndpointSettings`. The engine refuses
  these versions as it should.
- `TestPsShowMounts` bind-mounts a path below `/tmp`, which lies outside the default `/Users`
  share on the Mac and fails with `Mounts denied`.
- Legacy links beyond create-time checks (`TestLinksContainerNames`, `TestRenameLinkedContainer`),
  `--network container:` resolved at create (`TestContainerAPICreateOtherNetworkModes`) and
  `network connect` conflicts (`TestContainerWithConflictingNoneNetwork`) belong to the network
  area.

## Curating

- Exclude only what is out of Hafen's scope (Swarm, plugins, checkpoint, Windows), needs
  infrastructure the setup cannot provide (Docker Hub accounts, a local registry), or is broken
  in any remote-engine setup (tests that start their own `dockerd` without skipping for remote
  engines; the reference run on Docker shows them). Every `skip` needs a reason; the dashboard
  lists them.
- The pinned 978-case selection excludes the dedicated Build suite and `TestBuildAPI*`.
  About 55 tests that build an image as a fixture (`buildImage`, `build.Do`) remain in scope.
  Exercise BuildKit directly with [buildx.sh](../build/buildx.sh) on a disposable engine.
  Track a larger selection as a new series so that the denominators stay comparable.
- Moby's CI runs integration-cli with docker CLI 18.06.3-ce (`DOCKERCLI_INTEGRATION_VERSION`),
  which speaks API 1.38, below Hafen's minimum (1.44). The harness uses CLI 28.5.2 instead;
  tests that assert the old CLI's messages are excluded with that reason.
- `cargo xtask moby list` must stay green: CI runs it nightly.

## Updating Moby

Change `MOBY_TAG`/`MOBY_COMMIT`, `GO_VERSION` (from the release's Dockerfile), the Docker CLI
version and hashes, and the frozen-image digests in `xtask/src/moby/mod.rs`; run
`cargo xtask moby list` and fix `suite.txt`; run the suite against Docker for a new
`reference.json` and against Hafen.
