# BuildKit API

The Protobuf definitions Hafen needs to talk to `buildkitd` in the guest, copied unchanged:

| Files | Source | License |
|---|---|---|
| `github.com/moby/buildkit/api/services/control/control.proto`, `api/types/worker.proto`, `solver/pb/ops.proto`, `sourcepolicy/pb/policy.proto`, `session/upload/upload.proto` | [BuildKit v0.35.2](https://github.com/moby/buildkit/tree/v0.35.2) | Apache-2.0, Copyright The BuildKit Authors |
| `google/rpc/status.proto` (imported by `control.proto`) | [googleapis](https://github.com/googleapis/googleapis/blob/33303189ec9ea268e54e0bf1cf86fa933ebfc394/google/rpc/status.proto) at `33303189ec9ea268e54e0bf1cf86fa933ebfc394` | Apache-2.0, Copyright Google LLC |
| `grpc/health/v1/health.proto` (served by Hafen's own build sessions) | [grpc-proto](https://github.com/grpc/grpc-proto/blob/a0515b76877ff1298b0f430198043705a216541d/grpc/health/v1/health.proto) at `a0515b76877ff1298b0f430198043705a216541d` | Apache-2.0, Copyright The gRPC Authors |

The layout matches their import paths. BuildKit is the release in the guest root file system
(`guest/rootfs/rootfs.env`, `BUILDKIT_VERSION`). When it is updated, replace the BuildKit files
with the ones of the new tag and keep the version above in sync: the control API is backwards
compatible, but the proxy in `src/proxy.rs` edits `SolveRequest` by field number (see
`src/wire.rs`), so check its field numbers against the new `control.proto`.
