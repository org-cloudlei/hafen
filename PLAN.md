# Hafen: Master plan

> Goal: Hafen should become the best container platform for developers. Success is measured not by
> claims, but by public, reproducible benchmarks and conformance tests.

As of: 2026-12-14 · Status: Draft v0.2

**Changes since v0.1 (summary)**

- Scope clearly split into **v1.0 (macOS only)** and **post-v1.0** (Linux, Windows, GPU, snapshots, etc.).
- **UI: a single Rust app built with GPUI** instead of three native UIs (SwiftUI, WinUI 3, GTK 4). UniFFI is dropped.
- Local domains under **`*.hafen.test`** instead of `*.hafen.local` (`.local` is reserved for mDNS).
- **Compatible first, then fast:** a single runtime path until v1.0; the fast path only comes after the Moby tests are green.
- SLOs split into **v1.0 target** and **stretch target**, with published-port throughput on macOS as the headline metric.
- Platforms: **macOS 14+, Apple Silicon only**, later **Windows 11** (WSL 2 first, then HCS).
- Benchmark gate is statistical instead of a fixed 5% threshold.

---

## Contents

1. [Vision & principles](#1-vision--principles)
2. [Competitive analysis](#2-competitive-analysis)
3. [Target audience & positioning](#3-target-audience--positioning)
4. [Measurable goals (SLOs)](#4-measurable-goals-slos)
5. [Feature scope](#5-feature-scope)
6. [Architecture](#6-architecture)
7. [Tech stack](#7-tech-stack)
8. [UI decision: GPUI](#8-ui-decision-gpui)
9. [Performance strategy](#9-performance-strategy)
10. [UI/UX & design](#10-uiux--design)
11. [Security](#11-security)
12. [Quality, tests & benchmarks](#12-quality-tests--benchmarks)
13. [Build, release & distribution](#13-build-release--distribution)
14. [Repository structure](#14-repository-structure)
15. [Roadmap](#15-roadmap)
16. [Team & resources](#16-team--resources)
17. [Risks](#17-risks)
18. [Decisions (ADR overview)](#18-decisions-adr-overview)
19. [Next steps](#19-next-steps)

---

## 1. Vision & principles

**Vision:** Working with containers on your own machine should feel as if everything ran natively:
instant startup, no noticeable resource usage, a beautiful interface and no licensing worries.

**Principles**

1. **Compatibility first:** Docker CLI, Compose, buildx, kubectl, Dev Containers and Testcontainers work unchanged. Compatibility beats speed: an optimization that breaks Docker semantics does not ship.
2. **Measure, don't claim:** Every performance claim is backed by a CI benchmark that anyone can reproduce with `hafen bench`. Comparisons with competitors are only published once they have been re-measured with our own harness.
3. **Focus over breadth:** Better one excellent platform than three mediocre ones. v1.0 is macOS-only.
4. **One Rust core, one Rust UI:** Engine, CLI and desktop app are written in Rust. This keeps the team small and the behavior identical.
5. **Resources belong to the user:** The VM sleeps automatically, memory is returned to the host (balloon and free page reporting), and Hafen uses 0% CPU when idle.
6. **Open:** Apache-2.0, open roadmap, open RFCs.

---

## 2. Competitive analysis

| Criterion | Kiri | OrbStack | Docker Desktop | Colima | Podman Desktop |
|---|---|---|---|---|---|
| License | Apache-2.0 | proprietary, paid | proprietary, paid for companies | MIT | Apache-2.0 |
| Platforms | Mac/Win/Linux | Mac | Mac/Win/Linux | Mac/Linux | Mac/Win/Linux |
| Startup latency | very good | good | moderate | moderate | moderate |
| Port throughput | weak (user space) | good | good | moderate | moderate |
| Kubernetes | k3s, 1 cluster | 1 cluster | 1 cluster | k3s | kind/minikube |
| Linux machines | ✅ | ✅ | ❌ | ❌ | ❌ |
| Local domains + HTTPS | ✅ | ✅ | ❌ | ❌ | ❌ |
| GPU (macOS) | ❌ | ❌ | ❌ | (krunkit) | (libkrun) |
| UI | native | native (Mac) | Electron | none | Electron |
| Maturity | young (< 0.3) | stable | very stable | stable | stable |

> **Note on numbers:** All concrete competitor figures in this document (e.g. Kiri 2.55 ms,
> 10.3 Gbit/s) are **vendor claims** and have not yet been re-measured. Source, version and hardware
> are documented in `bench/sources.md`. Phase 0 re-measures them with our own harness.

**Gaps Hafen closes**

- **v1.0:** Top-tier latency **and** throughput on the Mac, open source and free for companies, local domains with HTTPS, built-in MCP server, publicly reproducible benchmarks.
- **Post-v1.0:** GPU (Vulkan) in containers on Apple Silicon, snapshots, multiple Kubernetes clusters, Podman API, agent sandboxes, network inspector.

---

## 3. Target audience & positioning

**Primary (v1.0):** Developers on Apple Silicon Macs who currently use Docker Desktop (license costs,
performance) or OrbStack (proprietary, paid), and their companies.

**Secondary (post-v1.0):** Windows developers (Docker Desktop replacement) and Linux users.

**Positioning per platform**

| Platform | Value proposition |
|---|---|
| macOS | Complete replacement for Docker Desktop and OrbStack: fastest engine, beautiful app, free. |
| Windows | Docker Desktop replacement without license costs, good VPN compatibility. |
| Linux | The engine is **not** the product (Docker Engine and Podman are free and good there); the extras are: app, local domains with HTTPS, Kubernetes, machines, MCP. Hafen can optionally drive an existing `dockerd` or Podman there. |

---

## 4. Measurable goals (SLOs)

The development Mac is the local baseline for Phases 0 and 1. Its configuration and the
conditions for repeatable comparisons are recorded in [bench/hardware.md](bench/hardware.md).
Measure both revisions on this same machine. Post-v1.0, add Linux and Windows measurements.

There are two tiers: the **v1.0 target** is a release criterion. The **stretch target** is the
direction after v1.0 and is only pursued if compatibility does not suffer.

| Metric (macOS) | Kiri (vendor claim) | **v1.0 target** | Stretch target |
|---|---|---|---|
| **Published-port throughput** | n/a (user-space proxy) | **≥ 40 Gbit/s** | ≥ 60 Gbit/s |
| `run alpine true` via the API, p50 / p99 | 2.55 / 4.72 ms | **≤ 5 / ≤ 10 ms** | ≤ 1.5 / ≤ 3 ms (fast path) |
| `run alpine true` via the CLI, p50 | 14.2 ms | **≤ 20 ms** | ≤ 12 ms |
| VM cold start to ready | 112 ms | **≤ 150 ms** | ≤ 80 ms (own VMM) |
| Wake from sleep | ~150 ms | **≤ 100 ms** | ≤ 50 ms |
| Daemon RAM while the VM sleeps | ~15 MB | **≤ 15 MB** | ≤ 8 MB |
| Idle CPU | 0.0% | **0.0%**, no timer wakeups > 1/s | – |
| Bind mount read, 1 GB (virtiofs) | n/a | **≥ 2 GB/s** | ≥ 3 GB/s |
| Bind mount, `npm install` on a large repo | n/a | **≤ 1.5× native** | ≤ 1.2× native |
| Kubernetes cluster ready (warm / cold) | ~20 s | **≤ 10 s / ≤ 20 s** | ≤ 8 s / ≤ 15 s |
| 10 idle containers, host RAM | ~420 MB | **≤ 400 MB** | ≤ 350 MB |
| App: cold start to first frame | n/a | **≤ 300 ms** | ≤ 150 ms |
| App: idle RAM | n/a | **≤ 80 MB** | ≤ 50 MB |
| Install size (without k3s) | n/a | **≤ 150 MB** | ≤ 100 MB |

- **k3s** and other optional components are downloaded on first use and do not count toward install size.
- **Linux throughput** is not a headline metric: natively on Linux, port forwarding is kernel DNAT anyway. It is still measured to prevent regressions.
- Every metric needs a reproducible benchmark and the statistical regression gate from chapter 12.

---

## 5. Feature scope

Legend: **v1.0** = release criterion · **v1.x** = after v1.0 on macOS · **later** = with Linux/Windows or research

### 5.1 Container engine

| Feature | Tier |
|---|---|
| **Docker Engine API** (current version, at least v1.47): containers, images, volumes, networks, exec, attach, logs, events, stats, system df, prune | v1.0 |
| Docker **Compose** compatibility including `watch`, profiles and healthchecks | v1.0 |
| **buildx/BuildKit** integrated, persistent cache, multi-arch builds | v1.0 |
| amd64 on Apple Silicon via **Rosetta 2**, QEMU user-mode fallback | v1.0 |
| Registry auth via Docker credential helpers | v1.0 |
| Testcontainers and Dev Containers officially tested | v1.0 |
| Fast path for container start (see chapter 9) | v1.x |
| **Podman libpod API** | later |

### 5.2 Networking

| Feature | Tier |
|---|---|
| Bridge, user networks with DNS, `host`, `none`, `container:`, IPAM | v1.0 |
| `-p`/`-P` for TCP and UDP with **forwarding without a user-space proxy** | v1.0 |
| **Directly routable container IPs** from the host | v1.0 |
| **Local domains** `<container>.hafen.test` and `<service>.<project>.hafen.test` | v1.0 |
| **Automatic HTTPS** via a local CA (system store, Firefox, Java keystore) | v1.0 |
| VPN compatibility: Cisco AnyConnect/Secure Client, GlobalProtect, Tailscale, WireGuard | v1.0 |
| IPv6 | v1.x |
| `hafen share <port>`: public tunnel (Cloudflare Tunnel, Tailscale Funnel, later our own relay) | v1.x |
| Network inspector: live connections and DNS queries per container, pcap export | later |

**Why `.hafen.test`:** `.local` is reserved for mDNS/Bonjour by RFC 6762 and causes delays and
conflicts on macOS. `.test` is reserved for testing by RFC 2606, will never be publicly
delegated, and resolves cleanly on macOS via `/etc/resolver/hafen.test`.
**Fallback** where no resolver can be set up (e.g. without admin rights): `*.hafen.localhost`
via a reverse proxy on `127.0.0.1:80/443` (browsers resolve `*.localhost` to loopback themselves;
this only works for HTTP/HTTPS, though).

### 5.3 Storage & files

| Feature | Tier |
|---|---|
| Volumes (named, anonymous), bind mounts, tmpfs | v1.0 |
| **virtiofs** with aggressive metadata caching, FSEvents-to-inotify bridge | v1.0 |
| **Automatic space reclamation:** fstrim, sparse disk with discard | v1.0 |
| Container and volume files in Finder under `~/Hafen` | v1.x |
| Image deduplication and **lazy pulling** (eStargz, SOCI, Nydus) | v1.x |
| **Snapshots** for containers, volumes, machines (reflinks) | v1.x, only once the storage layer is stable |
| **Sync mode** for very large repos (à la Mutagen) | later, only if virtiofs tuning is not enough |

### 5.4 Kubernetes

| Feature | Tier |
|---|---|
| **One** k3s cluster, freely selectable Kubernetes version, k3s downloaded on demand | v1.0 |
| LoadBalancer services on localhost and under `*.k8s.hafen.test`, ingress with HTTPS | v1.0 |
| Locally built images instantly available in the cluster (shared containerd store) | v1.0 |
| Cluster view in the app: pods, logs, exec, port forward, events | v1.x |
| In-place upgrade | v1.x |
| Multiple clusters at once, k0s and kind mode | later |

### 5.5 Linux machines

| Feature | Tier |
|---|---|
| `hafen machine create <name> --distro ubuntu\|debian\|fedora\|arch\|alpine` | v1.x |
| Home folder at the same path, same user, sudo, optional systemd | v1.x |
| SSH agent forwarding, Git credentials | v1.x |
| Cloud-init, templates, cloning via snapshot, NixOS | later |
| X11/Wayland forwarding for GUI apps | later |

### 5.6 GPU, hardware & extras

| Feature | Tier |
|---|---|
| Toggles for Rosetta and QEMU | v1.0 |
| **GPU on macOS:** Vulkan via virtio-gpu with Venus (MoltenVK) | research, requires own VMM (chapter 7.2) |
| GPU on Linux/Windows: NVIDIA Container Toolkit, CDI, ROCm | later |
| **Agent sandboxes:** isolated throwaway containers for AI agent code | v1.x |
| USB passthrough (usbip) | later |

### 5.7 Observability

| Feature | Tier |
|---|---|
| Live metrics per container (CPU, RAM, I/O, network) with history | v1.0 |
| Log viewer with search, filters, JSON pretty-print, multi-container view | v1.0 |
| Integrated terminal (exec) | v1.0 |
| `hafen doctor`: self-diagnosis for network, DNS, VPN, disk, certificates | v1.0 |
| File browser | v1.x |
| OpenTelemetry export, local trace viewer | later |

### 5.8 User interfaces

| Interface | Tier |
|---|---|
| **CLI** `hafen` (everything Docker does not cover), JSON output everywhere | v1.0 |
| **Desktop app** (GPUI) with menu bar icon (chapters 8 and 10) | v1.0 |
| **MCP server** `hafen mcp`: AI agents control containers, logs and clusters with permissions | v1.0 |
| **TUI** `hafen top` (ratatui) | v1.x |
| VS Code and JetBrains extensions | later |
| Raycast, Alfred, Shortcuts | community (Hafen provides a stable CLI/JSON API) |

### 5.9 Migration & integration

| Feature | Tier |
|---|---|
| `hafen import docker-desktop \| orbstack \| colima`: images, volumes, containers, contexts | v1.0 |
| `hafen import kiri \| podman` | v1.x |
| Docker and kubectl contexts are set automatically, clean way back with `hafen uninstall --restore` | v1.0 |
| Compatibility socket at `/var/run/docker.sock` (optional) | v1.0 |

### 5.10 Team & enterprise (still open source)

| Feature | Tier |
|---|---|
| Proxy support with PAC files and corporate CAs | v1.0 |
| Configuration via MDM (macOS profiles), central policies (registry allowlist, proxy, CA) | v1.x |
| Offline and air-gapped installation | v1.x |
| Intune profiles (Windows) | later |

---

## 6. Architecture

```
┌──────────────────────────────────────────────────────────────────────┐
│ Host (macOS)                                                          │
│                                                                       │
│  Desktop app (GPUI, Rust)    CLI · TUI · MCP server (Rust)            │
│            │                          │                               │
│            └──── hafen-client (gRPC over Unix socket) ──┘             │
│                               │                                       │
│                     hafend (Rust, tokio)                              │
│   ┌──────────────┬──────────────┬───────────────┬────────────────┐    │
│   │ Docker API   │ Hafen API    │ Kube proxy    │ (Podman API,   │    │
│   │ (Moby compat)│ (gRPC)       │               │  later)        │    │
│   └──────┬───────┴──────┬───────┴───────┬───────┴────────────────┘    │
│          └──── Engine core (state, events, scheduler) ──┘             │
│   ┌──────────────┬──────────────┬───────────────┬────────────────┐    │
│   │ VMM backend  │ Net stack    │ FS stack      │ DNS/TLS/domains│    │
│   │ VZ (v1.0)    │ vmnet,       │ virtiofs      │ local CA,      │    │
│   │ HVF (R&D)    │ route helper │               │ /etc/resolver  │    │
│   └──────┬───────┴──────┬───────┴───────┬───────┴────────┬───────┘    │
│  hafen-helper (privileged, minimal): routes, resolver, CA import       │
└──────────┼──────────────┼───────────────┼────────────────┼────────────┘
           │ vsock (control)    virtio-net  virtiofs        │
┌──────────▼──────────────▼───────────────▼────────────────▼────────────┐
│ Guest VM                                                               │
│  Linux LTS kernel, minimal custom config                               │
│  hafen-init (Rust, PID 1, static, musl)                                │
│   ├─ containerd (image store, snapshotter) + youki as OCI runtime      │
│   ├─ BuildKit                                                          │
│   ├─ k3s (loaded on demand)                                            │
│   └─ Machines as system containers (v1.x)                              │
└───────────────────────────────────────────────────────────────────────┘
```

**Key decisions**

- **One VM for everything** (containers, Kubernetes, machines). One kernel, shared memory. A machine only gets its own VM if it needs its own kernel (later).
- **One runtime path until v1.0:** All containers run through containerd with youki as the OCI runtime. A fast path via `clone3` directly from hafen-init only comes in v1.x, and only if it passes the full conformance suite (see chapter 9). This means there is only one behavior and one source of bugs until v1.0.
- **Platform backends behind traits** (`Hypervisor`, `NetBackend`, `FsBackend`). The engine core stays platform-independent and testable, and Linux and Windows can follow later without restructuring.
- **State** lives in SQLite (WAL) on the host, and events are streamed. The app responds immediately, even while the VM sleeps.
- **All interfaces speak the same gRPC API** via the shared `hafen-client` crate. The app is an ordinary client of the daemon; there is no FFI. If the app crashes, the containers keep running.

---

## 7. Tech stack

### 7.1 Core (host)

| Area | Choice | Rationale |
|---|---|---|
| Language | **Rust (stable)** | Performance, memory safety, one core and one UI in a single language |
| Async | tokio | De facto standard |
| HTTP/API | hyper and axum | Docker API over Unix socket (later named pipe) |
| Internal RPC | tonic (gRPC) plus Protobuf | Typed, streaming-capable, one client crate for app, CLI, TUI and MCP |
| Persistence | SQLite via rusqlite (WAL) | Robust, zero ops overhead |
| Logging/tracing | tracing plus OpenTelemetry | Unified, exportable |
| macOS APIs | objc2 crates | Virtualization.framework, Keychain, SMAppService |
| Config | TOML (serde) and JSON Schema | Validatable, documentable |

### 7.2 Virtualization

| Platform | Backend | Tier |
|---|---|---|
| macOS | **Virtualization.framework** (via objc2): stable, Rosetta, virtiofs | v1.0 |
| macOS | Own **Hypervisor.framework VMM** (rust-vmm crates) for faster boots, VM snapshots and virtio-gpu/Venus | Research track, staffed only after v1.0 |
| Windows | **WSL 2** first, then our own utility VM via **HCS** | later (beta with WSL 2, HCS by Windows GA) |
| Linux | Native, rootless via user namespaces, optional integration with an existing `dockerd`/Podman | later |

### 7.3 Guest

| Area | Choice |
|---|---|
| Kernel | Linux LTS, minimal custom config: virtio-*, ext4 (btrfs for snapshots in v1.x), overlayfs, Rosetta binfmt, BTF/eBPF |
| Init | **hafen-init** (Rust, statically linked, musl) |
| OCI runtime | **youki/libcontainer** (Rust); runc as fallback if conformance gaps appear |
| Images/snapshots | containerd (content store) plus overlayfs snapshotter; stargz/SOCI/Nydus in v1.x |
| Build | BuildKit |
| Kubernetes | k3s, downloaded on demand |
| Guest networking | nftables (v1.0), eBPF/XDP as an optimization (v1.x) |

### 7.4 User interfaces

| Area | Choice |
|---|---|
| Desktop app (all platforms) | **GPUI** (Rust, Apache-2.0), see chapter 8 |
| UI components | Own components built on GPUI; community component libraries (e.g. gpui-component) are evaluated in Phase 0 |
| Menu bar/tray | Via GPUI if supported, otherwise a separate Rust crate (e.g. `tray-icon`); to be resolved in Phase 0 |
| Updater (app) | Sparkle 2 on macOS (proven, EdDSA-signed) or our own updater; decision in Phase 3 |
| TUI | ratatui |
| Design tokens | A single Rust source (colors, spacing, typography) for app and TUI; export for website and docs |

### 7.5 Infrastructure

- **Monorepo** with a single Cargo workspace (there are no more Xcode, .NET or Meson projects).
- **CI:** GitHub Actions for builds and tests. Run virtualization benchmarks locally on the development Mac.
- **Releases:** cargo-dist plus our own packaging (.dmg, signed and notarized, Homebrew Cask).
- **Docs:** Astro Starlight at docs.hafen.dev.
- **Telemetry:** opt-in only, anonymous, self-hosted (Plausible or PostHog). Policy defined in Phase 0.
- **Crash reports:** opt-in, Sentry (self-hosted).

---

## 8. UI decision: GPUI

**Question:** Three native UIs (SwiftUI, WinUI 3, GTK 4) or one UI in Rust with **GPUI**?

**Background:** On 2026-12-09, Zed moved GPUI into its own repository
(`github.com/zed-industries/gpui`, Apache-2.0, new release on crates.io, docs at gpui.rs).
Zed and Delta build on it themselves, and Zed uses it to run on macOS, Windows and Linux.

### 8.1 Comparison

| Criterion | 3 native UIs (v0.1 plan) | **GPUI** |
|---|---|---|
| UI codebases | 3 (Swift, C#, Rust) | **1 (Rust)** |
| Bindings | UniFFI; for C# only the third-party `uniffi-bindgen-cs` | **none**, the app uses `hafen-client` directly |
| UI team size | ~2.5 FTE plus coordination | **~1.5 FTE** |
| Feature parity across platforms | hard, every feature built three times | **automatic** |
| Performance | very good | **very good** (GPU-rendered, built for 120 fps) |
| Platform-native look | ✅ automatic | 🟡 own design, conventions must be recreated |
| Accessibility | ✅ mature | 🟡 via AccessKit; maturity in the official repo to be checked in Phase 0 |
| Menu bar/tray, system integration | ✅ | 🟡 partly via extra crates |
| API stability | stable | 🟡 young (0.x), breaking changes possible |
| Ecosystem | large | 🟡 small, but growing |
| Web dashboard possible later | ❌ | ✅ according to Zed, GPUI can compile to WebAssembly |

### 8.2 Decision

**Hafen builds a single desktop app with GPUI for all platforms.**

Rationale: The project's biggest risk is scope, and three UI codebases are the single most expensive
item. With GPUI the entire product is in Rust, and the Linux and Windows apps come later with
almost no extra effort. The "more beautiful" goal is met through a distinct, carefully crafted design,
as Zed demonstrates, rather than through platform-native widgets.

### 8.3 Conditions (spike in Phase 0)

The decision is subject to a two-week prototype. GPUI is only adopted
if all must-have criteria are met:

| Criterion | Must / Should |
|---|---|
| VoiceOver can operate sidebar, lists, buttons, tabs and logs | Must |
| Full keyboard navigation, visible focus | Must |
| Menu bar icon with menu (GPUI or extra crate) | Must |
| Text input with IME, copy/paste, system shortcuts | Must |
| Log view with 100,000 lines scrolls smoothly (≥ 60 fps) | Must |
| Terminal view (e.g. with alacritty_terminal) can be embedded | Must |
| App cold start ≤ 300 ms, idle RAM ≤ 80 MB | Must |
| Dark/light mode and accent color follow the system | Should |
| Native app menu bar, window restoration, notifications | Should |
| Localization (Fluent) can be integrated | Should |

**Plan B**, if a must-have criterion fails: a SwiftUI app for macOS as a thin gRPC client of
`hafen-client` (via a small Swift gRPC client, no UniFFI). The architecture from chapter 6
remains unchanged. Plan B costs about 1 additional FTE once more platforms are added.

**Dependency strategy:** GPUI is pinned to a fixed version and only updated deliberately.
Hafen maintains a thin component layer of its own (`hafen-ui`) so that GPUI breaking changes only
have to be handled in one place. Bug fixes are contributed upstream.

---

## 9. Performance strategy

| Problem | v1.0 | v1.x / research |
|---|---|---|
| **Port throughput** (Kiri's weakness) | No user-space proxy. Direct routing via vmnet to the guest IP with a route helper, nftables DNAT in the guest. User-space proxy only as a fallback, with splice/zero-copy. | eBPF/XDP in the guest |
| Container start latency | containerd plus youki, image configs cached in RAM, warm containerd, logs are streamed | **Fast path:** `clone3` directly from hafen-init; pre-warmed namespaces only where hostname, cgroups, mounts and seccomp are demonstrably set identically to Docker. Enabled only with a green conformance suite, behind a feature flag. |
| CLI overhead | The real Docker CLI remains the default | Optional lightweight frontend `hafen docker …` |
| VM boot | Minimal kernel, initramfs-free boot, parallel device probing | VM snapshot/restore with our own HVF VMM |
| Wake from sleep | VM is paused instead of stopped, memory is preserved | – |
| File system | virtiofs with metadata caching and negative-lookup caching, FSEvents-to-inotify bridge | Sync mode, if needed |
| Memory usage | Free page reporting, balloon, shared image layers, lean daemon | KSM in the guest |
| Image pull | Parallel layer downloads, pull-through cache | Lazy pulling |
| Builds | Persistent BuildKit cache, Rosetta instead of QEMU, warm builder | – |

**Ground rule:** Every optimization needs a benchmark that shows the gain **and** a green
conformance suite. Without both, it is not merged.

---

## 10. UI/UX & design

**Guiding idea:** calm, fast, informative. The app feels like a tool made by professionals for professionals.

- **Main window:** a sidebar (containers, Compose projects, images, volumes, networks, Kubernetes, later machines, activity) and a detail view with tabs (overview, logs, terminal, stats, inspect, later files).
- **Compose projects** appear as groups, in v1.x with a service graph (dependencies and ports).
- **Menu bar:** status, running containers, quick actions, resource sparkline.
- **Command palette** (⌘K) for everything, plus keyboard shortcuts for every action.
- **Empty states with onboarding:** "Start your first container" with one click on a template.
- **Platform feel despite custom rendering:** macOS conventions are deliberately adopted (window chrome, shortcuts, context menus, settings window, SF Symbols-like iconography, system font).
- **Accessibility:** VoiceOver, full keyboard navigation, WCAG AA contrast. Automated checks of the accessibility tree in CI.
- **Dark and light** follow the system, as does the accent color.
- **Micro-interactions:** animations under 200 ms, no spinners for waits under 300 ms.
- **Localization:** German and English at launch (Fluent), community afterwards.
- **Design process:** Figma component library, tokens with a single source of truth in Rust, usability tests with 5 users per release cycle.

---

## 11. Security

- The daemon runs **without root**. A privileged helper (`hafen-helper`) is minimal, signed, connected via SMAppService/XPC, and responsible only for network routes, `/etc/resolver` and CA import.
- **Signed updates** (Ed25519 and SHA-256), reproducible builds, SBOM (CycloneDX), SLSA Level 3 provenance.
- **Local CA:** The key lives only in the Keychain, is restricted via name constraints to `hafen.test` and `hafen.localhost`, and can be revoked with a single command.
- Default seccomp profile as in Docker, AppArmor in the guest.
- **MCP server:** read-only by default; write actions (start, stop, exec, rm) require explicit per-project approval; all actions are logged.
- Agent sandboxes (v1.x): network policy, resource limits, auto-expire; later optionally one micro-VM per sandbox.
- Fuzzing of the API parsers (cargo-fuzz) from Phase 1, responsible disclosure process from the public beta, external audit before v1.0.

---

## 12. Quality, tests & benchmarks

**Test pyramid**

1. **Unit tests** in the Rust core (target: over 80% coverage in the engine core).
2. **Property and fuzz tests** for API parsers, network rules and file system mapping.
3. **Conformance:**
   - Moby integration tests (`integration/` and `integration-cli/`) against the Hafen API, with a public compatibility dashboard
   - OCI runtime-tools validation
   - Docker Compose E2E suite
   - Kubernetes conformance (Sonobuoy) for k3s
   - Testcontainers suites (Java, Go, Node, Python)
4. **E2E on real hardware**, including VPN scenarios and sleep/wake cycles.
5. **UI tests:** in-process GPUI tests (`#[gpui::test]`), screenshot comparisons, accessibility tree checks.
6. **Crash-consistency tests** for volumes and the VM disk (hard power-off under write load).

**Benchmarks**

- `hafen bench` ships with the product and runs the same suite against Docker Desktop, OrbStack, Kiri, Colima and Podman, if installed.
- Record the host configuration with local runs. Automated runs and publication at `bench.hafen.dev`
  require a separate, isolated runner. Never register the development Mac as a public CI runner.
- The methodology (iterations, warm-up, p50/p99, hardware, competitor versions) is openly documented.

**Regression gate (statistical instead of a fixed threshold)**

For measurements in the millisecond range, a fixed 5% threshold is too noisy. Instead:

- Every benchmark runs at least 30 times on the PR revision and on `main` (same Mac, interleaved).
- Comparison via Mann-Whitney U test plus effect size.
- **Merge is blocked** if the regression is significant (p < 0.01) **and** exceeds 5%.
- **Warning** if only one of the two criteria applies. A maintainer decides.
- Compare against the previous week to catch small cumulative regressions. The automated gate and
  trend workflows remain opt-in. Use the same comparison locally with `bench/gate.sh`.

---

## 13. Build, release & distribution

- **Channels:** `nightly` → `beta` → `stable`, automatic updates with delta updates.
- **Versioning:** SemVer. The supported Docker API version is documented.
- **macOS (v1.0):** **macOS 14 or later, Apple Silicon only**. Signed and notarized (.dmg), Homebrew Cask. Intel Macs are not supported: Rosetta for containers, GPU and newer Virtualization.framework features are only available on Apple Silicon anyway, and it saves an entire test matrix.
- **Windows (later):** **Windows 11 only** (x64 and ARM64), MSIX and winget, signed. Windows 10 is not supported, since its regular support ended in October 2025.
- **Linux (later):** .deb, .rpm, AUR, Nix, Flatpak (app), static CLI binary and install script.
- **Uninstallation** leaves no traces and restores Docker contexts, DNS and CA.

---

## 14. Repository structure

```
hafen/
├── crates/
│   ├── hafen-core/          # engine core, state, scheduler, events
│   ├── hafen-api-docker/    # Docker Engine API (Moby-compatible)
│   ├── hafen-api/           # own gRPC API (proto/)
│   ├── hafen-client/        # gRPC client for app, CLI, TUI, MCP
│   ├── hafen-vmm/           # hypervisor trait + backends (vz; later hvf, wsl, hcs)
│   ├── hafen-net/           # networking, port forwarding, route helper protocol
│   ├── hafen-fs/            # virtiofs tuning, FSEvents bridge
│   ├── hafen-dns/           # local domains, resolver, CA
│   ├── hafen-k8s/           # cluster management
│   ├── hafen-machine/       # Linux machines (v1.x)
│   ├── hafen-helper/        # privileged helper (minimal)
│   ├── hafend/              # daemon binary
│   ├── hafen-cli/           # CLI + TUI
│   ├── hafen-mcp/           # MCP server
│   ├── hafen-ui/            # own components + design tokens on GPUI
│   └── hafen-app/           # desktop app (GPUI)
├── guest/
│   ├── kernel/              # kernel config, patches, build scripts
│   ├── hafen-init/          # PID 1 in the guest
│   └── rootfs/              # minimal root file system
├── design/                  # Figma exports, icons
├── bench/                   # benchmark suite, runners, sources.md
├── tests/                   # E2E and conformance tests
├── docs/                    # Starlight docs
├── rfcs/                    # architecture decisions (ADR/RFC)
└── xtask/                   # build automation (cargo xtask …)
```

---

## 15. Roadmap

### Phases until v1.0 (macOS only)

| Phase | Period | Outcome |
|---|---|---|
| **0: Foundation** | Months 0–2 | Monorepo, CI, **benchmark harness measures the competition first**, ADRs for VMM, networking and FS, guest kernel and hafen-init boot, **GPUI spike** (chapter 8.3), port forwarding prototype via vmnet |
| **1: Engine MVP** | Months 2–6 | Docker API core (run/exec/logs/images/volumes), pull, bridge network, port forwarding without user-space proxy, virtiofs, CLI. **Internal alpha test** |
| **2: Compatibility** | Months 6–9 | Compose, BuildKit, Rosetta, Testcontainers green, over 90% of Moby integration tests green, `hafen import` (Docker Desktop, OrbStack, Colima), local domains with HTTPS |
| **3: Desktop app** | Months 5–10 (parallel) | GPUI app: containers, Compose groups, logs, terminal, stats, menu bar, onboarding, command palette. **Public macOS beta** from month 10 |
| **4: Polish** | Months 10–13 | Kubernetes (one cluster), MCP server, `hafen doctor`, VPN matrix, proxy/PAC, performance fine-tuning to v1.0 SLOs |
| **5: Hardening & v1.0** | Months 13–16 | Security audit, complete docs, 30 days of stable beta, bug fixing |
| **Buffer** | Months 16–18 | approx. 15% of the timeline; about 30% buffer in total, distributed across the phases |

**Criteria for v1.0:** all v1.0 SLOs from chapter 4 met, over 98% of Moby integration tests
green, Kubernetes conformance green, no open P0/P1 bugs, 30 days of stable beta without data loss,
external security audit with no open critical findings.

### After v1.0

| Release | Content |
|---|---|
| **v1.x (macOS)** | Linux machines, snapshots, fast path, lazy pulling, `share`, TUI, agent sandboxes, cluster view, MDM policies |
| **v2.0 (Linux)** | App and extras on Linux, native and rootless, optional integration with an existing `dockerd`/Podman |
| **v2.x (Windows)** | Windows 11 with WSL 2 as beta, then our own HCS utility VM |
| **Research** | Own HVF VMM, GPU (Venus/Vulkan), Podman API, multiple clusters, network inspector, IDE extensions |

---

## 16. Team & resources

### Team until v1.0 (full-time equivalents)

| Role | FTE |
|---|---|
| Rust/systems (VMM, guest, networking) | 2.5 |
| Rust (engine, API compatibility) | 2 |
| Rust/GPUI (desktop app) | 1.5 |
| Design (UI/UX) | 0.75 |
| QA, benchmarks, DevRel and docs | 1.25 |
| **Total** | **8** |

Compared with v0.1 (10 FTE), the separate macOS, Windows and Linux UI positions are dropped. Linux and
Windows will later need about 1–1.5 additional FTE each (backend and packaging, hardly any UI work).

**Hardware:** one Apple Silicon development Mac for the local engine, app and benchmarks.
Linux and Windows runners follow with the respective platforms. Distribution also requires
the Apple Developer Program, code signing and domains.

---

## 17. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| Scope grows again | high | Fixed tiers (v1.0 / v1.x / later), every new feature needs an RFC with a tier |
| Docker API compatibility has many edge cases | high | Moby test suite from Phase 1, public compatibility dashboard, one runtime path until v1.0 |
| VPN and proxy compatibility at companies | high | E2E matrix with common VPN clients from Phase 2 |
| GPUI is young (0.x, breaking changes, accessibility) | medium | Spike in Phase 0, pinned version, own `hafen-ui` layer, Plan B SwiftUI |
| Virtualization.framework limits optimizations (no Venus, limited snapshots) | medium | v1.0 SLOs deliberately achievable with VZ, HVF VMM as research track |
| Forwarding without a user-space proxy on macOS (vmnet permissions, entitlements) | medium | Privileged helper, prototype in Phase 0 |
| Competitors (OrbStack, Kiri) move fast | medium | Focus on measurable advantages, openness and free use for companies |
| Data loss in volumes and snapshots | very high | Conservative storage design, crash-consistency tests, backups before migrations, snapshots only in v1.x |
| Legal issues around benchmarks and compatibility claims ("Docker") | low | Descriptive mentions only, no logo, publish only self-measured numbers |

---

## 18. Decisions (ADR overview)

**Decided**

| # | Decision | Chapter |
|---|---|---|
| ADR-001 | v1.0 macOS 14+ only, Apple Silicon | 13, 15 |
| ADR-002 | Desktop app with GPUI for all platforms (subject to the spike) | 8 |
| ADR-003 | No FFI; all interfaces use the gRPC API via `hafen-client` | 6 |
| ADR-004 | Virtualization.framework for v1.0, own HVF VMM as research track | 7.2 |
| ADR-005 | Keep containerd in the guest (BuildKit, k3s), youki as OCI runtime | 7.3 |
| ADR-006 | One runtime path until v1.0, fast path only in v1.x | 6, 9 |
| ADR-007 | Local domains under `*.hafen.test`, fallback `*.hafen.localhost` | 5.2 |
| ADR-008 | Windows later: WSL 2 first, then HCS; Windows 11 only | 7.2, 13 |
| ADR-009 | Linux: extras rather than the engine as value proposition | 3 |
| ADR-010 | Statistical benchmark gate | 12 |
| ADR-011 | Podman API, multiple clusters, GPU, sync mode after v1.0 | 5 |

**Open**

- [ ] GPUI spike passed? (end of Phase 0)
- [ ] Menu bar icon: GPUI or extra crate?
- [ ] Updater: Sparkle 2 or our own updater?
- [ ] Finalize telemetry policy
- [ ] Confirm youki or runc as OCI runtime after the first conformance runs

---

## 19. Next steps

1. **Start Phase 0** with three parallel tracks:
   - Benchmark harness that measures Docker Desktop, OrbStack, Kiri and Colima. The vendor claims from chapters 2 and 4 are re-measured, and the SLOs are adjusted if needed.
   - Boot the guest kernel and hafen-init via Virtualization.framework, prototype port forwarding via vmnet.
   - GPUI spike according to the criteria from chapter 8.3.
2. **End of Phase 0:** review all ADRs against real measurements, then start Phase 1.
