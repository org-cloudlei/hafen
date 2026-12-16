# E2E and conformance tests

Unit tests live in the crates. The cross-cutting suites are built here (PLAN.md, chapter 12):

| Suite | Status |
|---|---|
| [`moby/`](./moby/README.md): Moby's `integration/` and `integration-cli/` tests against Hafen's Docker API (`cargo xtask moby`), with the public compatibility dashboard | works |
| [`images/cli.sh`](./images/cli.sh): image selection, export and login through the real `docker` CLI against a running `hafend` (`docker images REPO`, `docker save` by ID and tag, `docker rmi REPO@DIGEST`, a refused Docker Hub login; a successful one only with `HAFEN_TEST_HUB_USERNAME`/`HAFEN_TEST_HUB_TOKEN` for a test account) | selection, save/load and removal passed on the Mac. Authenticated Hub success still needs a test account |
| [Compose](./compose/README.md) | local health and lifecycle exercises passed with v2.40.3. Upstream suite acceptance remains open in #51 |
| [BuildKit](./build/buildx.sh) | all eight steps passed on Apple Silicon. Supply a disposable socket with `--docker-host` because this exercise prunes the build cache |
| [Internal alpha](./alpha/README.md) | private daemon and daily smoke exercise. The week of team feedback is tracked in #49 |
| OCI runtime-tools, Testcontainers, VPN matrix | planned |
