# Compose checks

Docker Compose runs on the client: it turns `compose.yaml` into ordinary Docker Engine API
calls. This directory checks Hafen's engine through the real `docker compose` CLI, in two ways:

| What | Files | Runs |
|---|---|---|
| Docker Compose's own E2E suite (`pkg/e2e`), pinned | `e2e.txt`, `../../xtask/src/compose/` | `cargo xtask compose run --docker-host …` |
| Short exercises of what Hafen must get right for Compose | `healthchecks.sh`/`.yaml`, `lifecycle.sh`/`.yaml` | each on its own, against any `hafend` |
| Both on a private, throw-away `hafend` (Mac) | `e2e.sh` | `tests/compose/e2e.sh` |

Issue #51 requires a green run of the full Compose E2E suite against Hafen. Each run reports
the results by area and [engine dependency](#dependencies). Skips and blocked tests count
separately. A partial run (`--area`, `--filter`) cannot establish full compatibility.

## On the Mac: `e2e.sh`

```sh
tests/compose/e2e.sh                               # exercises, then the whole suite
tests/compose/e2e.sh --no-exercises -- --area watch,profiles
tests/compose/e2e.sh --no-suite                    # only the exercises
tests/compose/e2e.sh --no-suite --load /path/to/busybox.tar
```

Both exercises use `busybox:1.37.0`. To test them independently of Docker Hub availability,
pass a `docker save` archive of that image with `--load`. The script loads it into the
private daemon. The upstream suite may need additional images or access to registries.

It builds and signs `hafend` (`cargo xtask sign`), runs `cargo xtask compose build`, and starts
a private `hafend` the way `tests/alpha/smoke.sh` does: own sockets, state database, containers
directory and data disk in a fresh `/tmp/hfc.XXXXXX`, its own MAC file in `target/compose/`.
Then it runs both exercises and `cargo xtask compose run` against that daemon's socket, and
stops it. Nothing of the user's `hafend`, docker contexts or credentials is read or changed. The
VM sees only the checkout's `target/compose/` directory, where the suite keeps its fixtures and
temporary directories. Kernel, rootfs and data template come from `~/.hafen/vm`
(`cargo xtask install-vm`) or `--kernel`/`--rootfs`/`--data-template`.

Exit codes: 0 the exercises passed and, unless `--no-suite`, the suite's [verdict](#the-verdict)
is green, 1 an exercise failed, 2 setup error or the suite could not run, 3 the exercises passed
except checks blocked by a missing engine endpoint, 4 the exercises passed but the suite is not
green (also every partial run). Everything of one run is in `target/compose/runs/<date>/`: the
suite's files (the script sets `--out`) and `e2e.json`, which the script writes on every exit,
also after a setup error or Ctrl-C:

```json
{"schema":1,"date":"…","hafen_commit":"…","exit_code":4,
 "exercises":[{"name":"healthchecks","state":"pass","exit_code":0}, …],
 "suite":{"state":"not-green","results":"target/compose/runs/<date>/results.json"},
 "hafend_logs":"target/compose/hafend/<date>"}
```

`exercises[].state` is `pass`, `blocked` or `fail`; `suite.state` is `not-run`, `could-not-run`,
`green` or `not-green`. `hafend`'s log and the guest console are kept in
`target/compose/hafend/<date>/`.

## The suite: `cargo xtask compose`

```sh
cargo xtask compose list                                        # no engine needed
cargo xtask compose build
cargo xtask compose run --docker-host unix:///tmp/hfc.x/docker.sock
cargo xtask compose run --docker-host … --area health,profiles  # partial run
cargo xtask compose run --docker-host … --filter TestWatch      # partial run
cargo xtask compose verdict target/compose/runs/<date>          # exit 0 only if green
```

- **Pinned inputs.** Compose v2.40.3 (commit checked after the fetch), the release Docker 28.5.2
  ships, of the same line as the Moby suite (`cargo xtask moby`) and API 1.51; Go 1.24.9 through
  `GOTOOLCHAIN` (checked against Go's checksum database, modules against Compose's `go.sum`); the
  static docker CLI 28.5.2 and buildx v0.29.1, both SHA-256 checked. All pins are in
  `xtask/src/compose/mod.rs`. Updating Compose means updating `e2e.txt` too: `list` fails on
  lines that match no test and on test files without an area.
- **Built as upstream does.** `make build` (tag `e2e`) and `make example-provider` into the
  source's `bin/build/`, where Compose's framework looks; the test binary with `go test -c`.
  Plugin mode (`docker compose`), every test of the package, no exclusions, `-test.parallel 4`
  (`--parallel`), `-test.timeout 90m` (`--timeout`). Compose's tests are client code: they build
  and run natively on the Mac (unlike Moby's, which need a Linux runner) and reach published
  ports at `localhost`, which `hafend`'s forwarder serves.
- **Only an explicit, empty engine.** The suite creates and removes containers, networks and
  volumes, and removes images by name. `run` therefore needs `--docker-host` (it never takes
  `DOCKER_HOST`, a docker context or a default socket), refuses an engine that is not Hafen
  unless `--reference` (a reference run against Docker), and refuses one with containers or
  volumes unless `--allow-nonempty`. The guards run before anything is downloaded or built.
- **Isolated environment.** The test binary starts from an empty environment: its own `HOME`
  (`target/compose/runs/<date>/home`) with a single docker context for that engine
  (`DOCKER_CONTEXT`), a private `config.json` and the pinned buildx. A placeholder
  entry in `auths` prevents automatic selection of a system credential helper. The pinned
  docker CLI comes first on `PATH`. The private daemon shares only `target/compose`,
  including the fixtures and temporary directories in `target/compose/tmp`. Compose's framework passes only `DOCKER_CONTEXT` to the CLI, not
  `DOCKER_HOST`, and copies `$HOME/.docker/contexts`; before the first test the harness checks
  that the CLI in that environment reaches the engine the guards checked.
- **Results** in `target/compose/runs/<date>/`: `results.json` (schema 2: the
  [verdict](#the-verdict), the package's test count `suite_total` and per test: file, area,
  needs, `upstream_skip`, status, duration, message), `summary.md` (also printed) and `e2e.log`,
  the full test output.
  As with the Moby harness, a test binary that dies mid-run is restarted for the tests that had
  not started (at most 5 times); every selected test gets exactly one result.

Upstream quirks the harness handles: Compose's `copyLocalConfig` copies `~/.docker/config.json`
only when it is *missing* (an inverted check), so the file must exist or every test fails in
`NewCLI`; its framework looks for buildx in system plugin directories before failing over, so
the harness puts the pinned one into its `HOME`; and its `findExecutable` would resolve the
example provider through `COMPOSE_E2E_BIN_PATH` too, so the harness builds into `bin/build/`
instead of setting it.

### The verdict

`results.json` carries `verdict: {green, reasons}`, the summary prints it first, and
`cargo xtask compose verdict <run dir>` recomputes it from the file's tests (and refuses a file
whose stored verdict does not match them). A run is **green** only if

- it selected every test of the pinned package (no `--area`/`--filter`), and `results.json` has
  exactly one result for each of them (`suite_total`);
- the engine is Hafen (a `--reference` run is never green);
- no test failed or was blocked; and
- every skipped test is one of upstream's unconditional skips: the test's first statement is
  `t.Skip`, read from the pinned source (`upstream_skip`), never from a list kept here. In
  v2.40.3 these are `TestAttachRestart`, `TestComposeModel` and `TestNetworkConfigChanged`
  (`cargo xtask compose list` marks them). A skip a test decides at run time, e.g. on the
  engine's version or on `CI`, is not green.

Issue #51 needs a green verdict from a run against Hafen.

### Reading the summary

| Status | Meaning |
|---|---|
| `pass` | The test passed. |
| `fail` | The test failed, or the test binary died while it ran. |
| `skip` | The test skipped itself (Compose's own reasons, e.g. `TestComposeModel`). Not a pass. |
| `blocked` | The test never ran (the binary kept dying, or exited before it). Not a pass. |

The summary groups failed and blocked tests by the engine operations they exercise.
Check the test log before attributing a failure to an endpoint. The **none listed** row
counts tests without a dependency label.

### Dependencies

`e2e.txt` assigns each test an area and lists relevant engine features. These labels help
locate affected tests across areas. Every test still runs and counts.

| Dependency | Tests | What Compose uses it for |
|---|---|---|
| `build` (#52) | all of `build_test.go` and `cancel_test.go`, all of `watch_test.go` (every watched fixture service has `build:`), and 8 more | `build:`, `up --build`, `run --build`, `compose build`, watch `rebuild` |
| `archive` (`docker cp`) | `TestCopy`, the watch `sync` tests, `TestConfigFromEnv`, `TestSecretFromEnv`, `TestSecretFromInclude`, `TestConvertAndTransformList` | `compose cp`; watch `sync` uploads files with `PUT /containers/{id}/archive`; secrets and configs from `environment:` or `content:` are copied into the container the same way; `compose bridge` copies its output out |
| `commit` | `commit_test.go` | `compose commit` |
| `export` | `export_test.go` | `compose export` |
| `pause` | `pause_test.go` | `compose pause`/`unpause` |
| `top` | `TestLocalComposeUp` (its `top` subtest) | `compose top` |
| `stats` | none in v2.40.3 | (`compose stats` has no E2E test) |

`cargo xtask compose list` prints every test with its area and reasons; 47 of the 145 tests need
at least one of these. Compose's `pkg/e2e` also exercises engine options that are not
Compose-specific and that Hafen does not implement yet; they show up as failures without a
dependency, e.g. IPC modes (`TestIPC`), the `fluentd` logging driver (`TestLoggingDriver`) and
image volumes (`TestImageVolume`).

## `healthchecks.sh`

```sh
tests/compose/healthchecks.sh [--docker-host unix:///path/to/docker.sock]
```

Runs the project `healthchecks.yaml` (a pinned busybox from Docker Hub, nothing to build) against
a running `hafend` (default `unix://$HOME/.hafen/run/docker.sock`; `DOCKER_HOST` is set for the
script only, no docker context is changed) and checks:

1. `docker compose up --wait db web` starts `web` only after the first passing probe of
   `db` (`condition: service_healthy`). The script starts `nocheck` separately and verifies it
   runs with `Test=["NONE"]` and no health state. Compose v2.40.3 rejects disabled checks in
   `--wait` because its running-state fallback requires an absent health configuration.
   Services of an inactive profile must remain absent.
2. `docker compose --profile failing up --wait` fails because `broken` turns `unhealthy`; its
   probe output is in its health log, and `blocked`, which waits for it, is created but never
   started.
3. `docker compose down` removes everything of the project.

It needs bash, the docker CLI with Compose v2.20 or newer (`start_interval`) and python3. Exit
codes: 0 passed, 1 a check failed, 2 setup error.

## `lifecycle.sh`

```sh
tests/compose/lifecycle.sh [--docker-host unix:///path/to/docker.sock]
```

Runs the project `lifecycle.yaml` (busybox only, nothing to build) from a scratch project
directory and checks, in order:

1. `up`: `after` starts only once `once` exited 0 (`service_completed_successfully`), the
   inactive `tools` profile creates nothing, and containers, networks and the volume carry
   Compose's project labels (`com.docker.compose.project`, `.service`, `.container-number`,
   `.oneoff`, `.config-hash`, `.depends_on`, `.network`, `.volume`, …) next to their own; label
   filters on containers, networks and volumes find exactly the project's objects, and
   `compose ls` lists it.
2. Service DNS on the project network (`worker` and `<project>-worker-1`), `exec`, `logs`.
3. `stop`, `start`, `restart` and `kill --signal SIGKILL` of single services.
4. `run --rm` of a profiled service: it runs and its one-off container is removed.
5. `up` again keeps unchanged services; a changed environment recreates `app`, which keeps its
   named volume's data, and nothing else.
6. `up --scale worker=3`, numbered replicas, then back down to one.
7. `watch`: the `restart` action restarts `app`; the `sync` action copies a file into it. `sync`
   needs `PUT /containers/{id}/archive`: if the engine answers that route with 404 "page not
   found", the check is reported as BLOCKED and the script exits with 3, never 0.
8. `down --volumes --remove-orphans`: no container, network or volume of the project is left.

It needs bash (3.2 works), the docker CLI with Compose v2.22 or newer, python3 and curl. Exit
codes: 0 every check passed, 1 a check failed, 2 setup error, 3 every check that ran passed but
some were blocked by a missing endpoint.

The engine side of health checks is also covered by the Moby suite's health tests (`cargo xtask
moby run`) and by `hafen-api-docker`'s VM test (`cargo xtask vm-test`); both run only on an Apple
Silicon Mac.
