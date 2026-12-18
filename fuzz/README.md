# Fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets (libFuzzer, AddressSanitizer)
for every parser of untrusted input in Hafen (PLAN.md, chapters 11 and 12). Each target feeds
random inputs, mutated from the committed seeds, into the parser and fails on any panic,
overflow, assertion or memory error.

## Running

The fuzzers need a nightly toolchain; the rest of the repository stays on the toolchain of
`rust-toolchain.toml`, so never change that file for fuzzing.

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked

cargo xtask fuzz                        # every target, 60 s each
cargo xtask fuzz --time 600 docker_api  # one target, 10 minutes
cargo xtask fuzz --list                 # the targets
cargo xtask fuzz --build                # build only

# By hand, from the repository root (new inputs go to the first directory):
cargo +nightly fuzz run dhcp fuzz/corpus/dhcp fuzz/seeds/dhcp -- -max_total_time=60
# Reproduce a crash:
cargo +nightly fuzz run dhcp fuzz/artifacts/dhcp/crash-<hash>
```

`HAFEN_FUZZ_TOOLCHAIN` makes `cargo xtask fuzz` use another toolchain than `nightly` (CI pins a
dated nightly in `.github/workflows/fuzz.yml`). Works on Apple Silicon Macs and on Linux.

The working corpus (`corpus/`), crashes (`artifacts/`) and the build (`target/`) are ignored by
git. When a run finds an input worth keeping (a new shape, a crash that was fixed), copy it into
`seeds/<target>/`, ideally minimized (`cargo +nightly fuzz tmin <target> <file>`).

## Targets

| Target | Parses | Input |
|---|---|---|
| `docker_api` | The Docker Engine API end to end (`Api::handle`): routing, version prefixes, query strings and filters, `POST /containers/create` bodies (validation, image merge, mounts, OCI spec), the container lifecycle with user resolution, exec, logs and resize, volumes with copy-up, image endpoints with `X-Registry-Auth`, pull, tag, load, save and `/auth`; in-memory runtime, volumes and image store on a paused clock, container logs in a fresh temporary directory removed after every input | Up to 8 requests, `METHOD /target`, header lines, a blank line, the body; separated by `\n=====\n` |
| `container_config` | A create body together with an image's config, `/etc/passwd` and `/etc/group`: `validate_and_default`, `merge_image`, `spec::build`, `user::resolve` | `body JSON \0 image config JSON \0 passwd \0 group` |
| `docker_query` | `version::split_path`, `Query` (decoding, `bool`, `int`, `filters`), signals, wait conditions, container names, platforms, single and all-tags pull queries, tag queries, image routes | `path?query` |
| `image_reference` | Docker's reference grammar (round trip through every rendering), `containerd::reference::normalize`/`id_prefix`, pull progress messages | A reference, then `event\|media type\|digest\|progress\|total` lines |
| `registry_auth` | `X-Registry-Auth`: lenient base64 of `AuthConfig` JSON, credential choice | The header value |
| `image_manifest` | Registry documents as read back from containerd: index/manifest parsing, platform selection, image config, manifest sizes, RFC 3339 `created` (through `hafen_api_docker::fuzzing`, `cfg(fuzzing)`) | `media type \n blob` |
| `guest_control` | `hafen-init`'s side of the control protocol: frame decoder, `HostMessage` Protobuf, `control::handle` with port mappings (nftables rendering and netlink batch), shares, `ReadRootfsFiles`, `CopyUp` and `MakeWorkdir` planning, `ListProcesses` (request bounds, reply size), bridge networks and sandboxes (rtnetlink messages and the `hafen_net` rule set rendered, nothing applied), shutdown | The host's byte stream |
| `guest_client` | `hafend`'s side: `ControlClient` handshake and every call against a guest that sends arbitrary bytes | The guest's byte stream |
| `dhcp` | DHCP answers (`dhcp::parse`), the lease, its timing, `resolv.conf` | One UDP payload |
| `route_helper` | The privileged route helper's inputs (`hafen-net`): XPC request and reply fields (`Request::decode`, `decode_reply`, round trip), the kernel's `NET_RT_DUMP` routing table (`rtmsg::parse_dump`), then `check_gateway`, `plan` and `stale` on the result | `op \0 gateway \0 destinations \0 routing table dump` |
| `guest_parsers` | Kernel command line, `/proc/self/mountinfo` (unmount order), cgroup files, `/proc/uptime`, a process's `stat`/`status`/`cmdline` (`docker top`), interface names, nf_tables netlink replies; `docker cp` uploads (`archive::tar` entries, `archive::paths` names, `copyUIDGID` account files) | A selector byte, then the content |
| `fuse_requests` | The experimental own file server (`hafen-fuse`, RFC 0001): `abi::Request::parse` for every opcode (names never `.`, `..` or with `/`), the relay's framing by length field and barrier recognition | A stream of FUSE messages, each led by its length |

The seeds are real shapes: request bodies as the `docker` CLI 28 sends them for `docker run`,
pulls with credentials, OCI and Docker manifests and image configs as registries serve them,
the control frames `hafend` and `hafen-init` exchange, DHCP offers and ACKs as VZ's NAT
(`bootpd`) sends them, and `/proc` files of a running guest.

## Adding a target

1. Add `fuzz_targets/<name>.rs` and a `[[bin]]` entry in `Cargo.toml`; shared fakes go into
   `src/lib.rs`. A target must not do I/O beyond what the code under test does (no files, no
   network), so every crash is the parser's. Where the code under test writes files itself
   (container logs), point it at a directory the harness empties after every input
   (`ContainersDir`), so long runs do not fill the disk.
2. Add seeds in `seeds/<name>/` and the target to the matrix in `.github/workflows/fuzz.yml`.
   The xtask unit tests check that the nightly matrix lists every target exactly once.
3. A parser private to its crate gets a small hook behind `#[cfg(fuzzing)]` there (see
   `crates/hafen-api-docker/src/fuzzing.rs`), not a public API.
4. Run it for a few minutes. Fix every crash in the parser itself, with a regression unit test
   next to it.

## Keeping the harness current

The fuzz workspace is not built by `cargo xtask ci`, so engine changes can break it unnoticed:

- When a trait the fakes implement grows (`ContainerRuntime`, `VolumeRuntime`, `ImageStore`,
  `NetSystem`, …), extend the fake in `src/lib.rs` with deterministic, bounded behavior and add
  a seed that reaches the new path.
- When a typed guest call is added, exercise both sides and update the ordered reply IDs in
  `seeds/guest_client/session` so later calls still receive a matching reply.
- When a fuzzed crate gains a dependency, update `fuzz/Cargo.lock` (`cargo +nightly fuzz build`
  once without `--locked`, from the repository root) to the versions of the root `Cargo.lock`.
- Check with `cargo xtask fuzz --build` and a short `cargo xtask fuzz --time 30`.

## Crashes found so far

| Target | Where | Fix |
|---|---|---|
| `container_config` | `spec::build`: `NanoCpus * 100000` overflowed for large `NanoCpus` | Divide instead (`nano_cpus / 10_000`), same result |
| `image_manifest` | `oci::unix_seconds`: out-of-range fields of a registry's `created` time overflowed | Every field is checked against its RFC 3339 range |
| (review while writing `image_manifest`) | Image size: manifest, config and layer sizes from the registry were summed without overflow checks | `Manifest::content_size` saturates, negative sizes count as 0 |
