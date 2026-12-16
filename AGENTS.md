# Hafen

Hafen is a Rust container platform for Apple Silicon Macs running macOS 14+.
Host crates live in `crates/`. The Linux guest lives in `guest/` and targets
`aarch64-unknown-linux-musl`.

[PLAN.md](PLAN.md) governs scope, architecture and performance targets. Check the
relevant section and ask if guidance conflicts. Stay within the current tier in
chapter 5. Use the [RFC template](rfcs/0000-template.md) for changes to scope or ADRs.

Keep shared agent instructions here. `CLAUDE.md` imports this file.
See [CONTRIBUTING.md](CONTRIBUTING.md) for the project layout and full command guide.

## Everyday commands

| Task | Command |
| --- | --- |
| Set up tools and hooks | `brew bundle && cargo xtask setup` |
| Run the desktop app and daemon | `cargo xtask dev` |
| Build host crates | `cargo build` |
| Test one crate | `cargo nextest run -p <crate>` |
| Format | `cargo xtask fmt` |
| Run local CI checks | `cargo xtask ci` |

After guest changes, rebuild with `cargo xtask rootfs` (requires Docker) before
running `cargo xtask dev` or `cargo xtask vm-test`. VM binaries require signing.
Use `cargo xtask sign` before starting `target/debug/hafend` directly.

## Architecture

- Preserve Docker semantics. Performance changes need benchmarks showing a gain
  and passing conformance tests.
- All Hafen clients use gRPC through `hafen-client`. Keep v1 additive and never
  reuse field numbers. Append database migrations and leave released ones intact.
- Use Virtualization.framework on the host and containerd + youki in the guest.
  Keep platform code behind traits and gate macOS code with `#[cfg(target_os = "macos")]`.
- Use `*.hafen.test` for local domains. Avoid idle polling and timer wakeups above 1 Hz.

## Code and tests

- Use English and Rust 2024 with the pinned toolchain. Follow rustfmt and Clippy.
  Give any local lint exception a `reason`. Restrict unsafe code to approved FFI
  crates and document each block with a `// SAFETY:` comment.
- Use `thiserror` in libraries, `anyhow` with context in binaries and `tracing` for
  logs. Use `unwrap()` only in tests. CLI commands must support `--json`.
- Declare versions in the root `[workspace.dependencies]` and inherit them in crates.
  Justify new dependencies, check licenses with `cargo deny check`, forbid Git
  dependencies and keep `Cargo.lock` committed.
- Test new behavior. Separate pure logic from system calls and gate Mac-specific
  tests on macOS and aarch64. Update affected docs and run `cargo xtask ci`.

## Protect user data

- Give test daemons private `--socket`, `--docker-socket`, `--state` and
  `--containers-dir` paths. Keep sockets short under `/tmp`. For VM tests use a
  scratch `--data-disk` with `--data-template`, or pass `--no-data-disk`.
- Never replace, shrink or reformat an existing `data.img`. Leave disk images
  referenced by saved VM state untouched. Never change the user's Docker context.

## Repository rules

- Commit, push, merge or release only on explicit request. Use Conventional
  Commits and link PRs to their issues with `Closes #123`.
- Never weaken toolchain pins, license checks, lints, CI or security settings to pass checks.
- Publish competitor figures only when sourced in [bench/sources.md](bench/sources.md).
