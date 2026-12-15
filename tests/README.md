# E2E and conformance tests

Unit tests live in the crates. The cross-cutting suites are built here (PLAN.md, chapter 12):

| Suite | Status |
|---|---|
| [`moby/`](./moby/README.md): Moby's `integration/` and `integration-cli/` tests against Hafen's Docker API (`cargo xtask moby`), with the public compatibility dashboard | works |
| OCI runtime-tools, Compose E2E, Testcontainers, VPN matrix | planned |
