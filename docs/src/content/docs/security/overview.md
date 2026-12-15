---
title: Security model
description: How Hafen is designed to be secure, and how to report a vulnerability.
---

## Reporting a vulnerability

Please do **not** report security vulnerabilities in public issues. Use
[GitHub Security Advisories](https://github.com/org-cloudlei/hafen/security/advisories/new)
instead. Details are in
[SECURITY.md](https://github.com/org-cloudlei/hafen/blob/main/SECURITY.md).

## Design (planned)

Most of the following is not implemented yet. It describes the security design from
[PLAN.md, chapter 11](https://github.com/org-cloudlei/hafen/blob/main/PLAN.md#11-security).

- **No root daemon.** `hafend` runs as your user. A minimal, signed privileged helper handles
  only network routes, `/etc/resolver` and importing the local CA. A prototype of its route part
  exists (opt-in, not installed by default): it only accepts a client with Hafen's code
  signature, only adds private routes through the VM that do not overlap your networks or VPN
  routes, and removes them when `hafend` stops. Threat model:
  [`crates/hafen-helper/README.md`](https://github.com/org-cloudlei/hafen/blob/main/crates/hafen-helper/README.md).
- **Local CA** for HTTPS on local domains: the key lives only in the Keychain, is restricted to
  `hafen.test` and `hafen.localhost`, and can be revoked with a single command.
- **Containers:** a default seccomp profile as in Docker, AppArmor in the guest VM.
- **Signed updates**, reproducible builds, an SBOM and build provenance.
- **MCP server:** read-only by default; write actions need explicit per-project approval and
  are logged.
