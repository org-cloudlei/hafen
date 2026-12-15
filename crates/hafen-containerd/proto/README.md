# containerd API

The Protobuf definitions of containerd's gRPC API, copied unchanged from
[containerd v2.4.3](https://github.com/containerd/containerd/tree/v2.4.3/api) (Apache-2.0,
Copyright The containerd Authors), the release in the guest root file system
(`guest/rootfs/rootfs.env`). The layout matches their import paths (`types/descriptor.proto`).

Only what Hafen uses is here: the services `containers`, `content`, `diff`, `events`, `images`,
`leases`, `namespaces`, `snapshots`, `streaming`, `tasks`, `transfer` and `version` with the types
and events they need, plus the runc shim options. Left out: `introspection` (imports
`google/rpc/status.proto`), `mounts`, `sandbox`, the ttrpc event service and the shim/runtime APIs.

When the guest's containerd is updated, replace the files with the ones of the new tag (the API is
backwards compatible within containerd 2.x) and keep the version above in sync.
