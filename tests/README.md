# E2E and conformance tests

Unit tests live in the crates. The cross-cutting suites are built here (PLAN.md, chapter 12):

| Suite | Status |
|---|---|
| [`moby/`](./moby/README.md): Moby's `integration/` and `integration-cli/` tests against Hafen's Docker API (`cargo xtask moby`), with the public compatibility dashboard | works |
| [`images/cli.sh`](./images/cli.sh): image selection, export and login through the real `docker` CLI against a running `hafend` (`docker images REPO`, `docker save` by ID and tag, `docker rmi REPO@DIGEST`, a refused Docker Hub login; a successful one only with `HAFEN_TEST_HUB_USERNAME`/`HAFEN_TEST_HUB_TOKEN` for a test account) | written, not yet run on a Mac |
| OCI runtime-tools, Compose E2E, Testcontainers, VPN matrix | planned |
