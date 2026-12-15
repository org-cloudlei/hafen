# Docker's default seccomp profile

`default.json` is Moby's default seccomp profile, copied unchanged from
[moby/profiles](https://github.com/moby/profiles) tag `seccomp/v0.3.0`
(`seccomp/default.json`, SHA-256
`6416b47770785a41ac59073cdc77d9fe98517df2799dc83ef207e622de3053f6`), the version Docker Engine
`docker-v29.10.2` vendors. License: Apache-2.0, Copyright The Moby Authors (the same license as
Hafen; see `LICENSE` at the repository root).

`../seccomp.rs` turns it into the OCI spec's `linux.seccomp` the way Moby's `setupSeccomp`
(`seccomp_linux.go` of the same tag) does.

To update it: copy the new `default.json` from a `seccomp/vX.Y.Z` tag of moby/profiles, update
the tag, hash and Docker version here and in `../seccomp.rs` (`MOBY_PROFILES_VERSION`), compare
`seccomp_linux.go` and `seccomp.go` with the port, and regenerate the self-test's copy of the
resulting profile (`guest/rootfs/selftest/seccomp-default.json`; the test
`selftest_profile_is_current` prints how).
