# hafen-helper: the privileged route helper (prototype)

Status: **prototype** for #20 and the technical part of #18 and #19. It is opt-in, not installed by
anything, and Hafen works without it. Nothing here needs the restricted
`com.apple.vm.networking` entitlement.

## What it does

The helper does one thing today: it adds host routes for container networks through the VM's
address, for example

```text
172.17.0.0/16  via 192.168.64.11 (the guest)  on bridge101 (VZ NAT)
```

With such a route, the Mac reaches container IPs directly. The guest already forwards that traffic
onto its bridges in the kernel (`ip_forward=1`, `rp_filter=0`, forward chain policy `accept`), so
no proxy is involved. That is how a Linux Docker host reaches its containers. PLAN.md lists this
as "directly routable container IPs" (5.2) and as the route helper (9).

It does **not** make `localhost:<port>` proxy-free (see [Localhost](#localhost-semantics)). Published ports keep
using `hafend`'s user-space forwarder for `localhost` and LAN addresses, and the guest's
nftables DNAT for the guest address. Those paths do not change, with or without the helper.

| Path from the Mac | Without the helper | With the helper (`hafend --route-helper`) |
|---|---|---|
| `localhost:<port>`, LAN address `:<port>` | `hafend` forwarder (user space) → guest DNAT | same |
| `<guest IP>:<port>` | guest DNAT (kernel, no proxy) | same |
| `<container IP>:<any port>` | not reachable (goes to the default route) | routed through the guest (kernel, no proxy) |

## Pieces

| Where | What |
|---|---|
| `crates/hafen-net` | Pure logic, no `unsafe`: `Ipv4Prefix`, the policy (`policy.rs`), the XPC message fields (`protocol.rs`), and the BSD routing messages and `NET_RT_DUMP` parser (`rtmsg.rs`). Fuzzed by `fuzz/fuzz_targets/route_helper.rs`. |
| `crates/hafen-helper/src/server.rs` | Request handling, route ownership per client, rollback and crash recovery, over a `RouteTable` trait. |
| `crates/hafen-helper/src/system.rs` | The real table: `PF_ROUTE` socket (`RTM_ADD`/`RTM_DELETE`), `sysctl NET_RT_DUMP`, `getifaddrs`. |
| `crates/hafen-helper/src/xpc.rs` | XPC (C API): the Mach service listener and the client, both pinning the peer's code signature. |
| `crates/hafen-helper/src/service.rs` | `SMAppService` status, register and unregister of the launchd daemon. |
| `crates/hafen-helper/launchd/dev.hafen.helper.plist` | The daemon's launchd plist (goes into the app bundle). |
| `crates/hafend/src/routes.rs` | The client side in `hafend`, behind `--route-helper` (`HAFEN_ROUTE_HELPER`), off by default. |

## XPC interface

The interface is the Mach service `dev.hafen.helper`. It takes flat dictionaries with protocol
`version` 1. Every request gets the same reply: the caller's gateway, its active routes, and the
destinations that were refused, each with a reason. An error string replaces the reply when the
request is malformed or its gateway is refused.

| `op` | Fields | Effect |
|---|---|---|
| `status` | – | nothing |
| `sync` | `gateway`, `destinations` (comma-separated prefixes) | the caller's routes become exactly `destinations` via `gateway` |
| `clear` | – | removes the caller's routes |

There are no other operations. The helper cannot run commands, touch files or change anything else.

## Permission checks

These checks run in the helper as root, on every request:

1. **Code signature of the client.** `xpc_connection_set_peer_code_signing_requirement` runs on the
   listener and on each peer connection. The requirement is fixed at build time
   (`HAFEN_HELPER_CLIENT_REQUIREMENT`). A helper built without one **refuses to serve**. Tested:
   a matching client is served, a non-matching one gets no reply, and an invalid requirement is
   rejected.
2. **Code signature of the helper**, checked by the client (`HAFEN_HELPER_REQUIREMENT`). Tested:
   a client refuses a helper that does not match.
3. **Strict parsing.** Only strings and `uint64` values are read, each string is capped at 4 KiB,
   prefixes are canonical (no host bits, no `+`, no leading zeros), and a list holds at most 64.
4. **Gateway.** It must be a private address in the network of an interface named `bridge<N>`
   (vmnet's NAT bridges). It must not be that interface's own address, its network address or its
   broadcast address. This rules out the LAN, VPN tunnels and loopback as next hops.
5. **Destinations.** Each one must be RFC 1918, `/8`–`/30` long, and must not overlap another
   destination in the request, any interface's network (LAN, VM network, VPN addresses), any
   route the helper does not own (VPN routes, other VM tools, static routes), or another client's
   routes. The default route and kernel-cloned host routes do not count. Each conflict is refused
   on its own, with its reason.
6. **The kernel.** Route changes go through the routing socket as root. A change the kernel
   refuses comes back per route (for example `EEXIST`).

## Lifecycle

1. **Install** (app, not done in this prototype): `Hafen.app` ships
   `Contents/MacOS/hafen-helper` and
   `Contents/Library/LaunchDaemons/dev.hafen.helper.plist`. The app calls
   `SMAppService.daemonServiceWithPlistName("dev.hafen.helper.plist").register()`
   (`hafen-helper service register` from inside the bundle). macOS then asks the user to approve
   it in System Settings › General › Login Items & Extensions. Until approved, the status is
   `requires approval` and nothing runs.
2. **Use.** `hafend --route-helper` connects to the Mach service when the guest's networks are
   configured (VM start, network create or remove) and sends `sync`. launchd starts the helper
   as root on the first message.
3. **Rollback.** Routes belong to the XPC connection that created them. When `hafend` exits or
   crashes, the connection closes and the helper deletes them. The kernel also deletes them
   when the VM's bridge goes away. They never survive a reboot, because nothing is written to
   disk.
4. **Crash recovery.** The helper marks its routes with `RTF_PROTO1 | RTF_PROTO2`. At every start,
   before serving anyone, it deletes marked, non-cloned, private routes on `bridge<N>`
   interfaces that a previous process left behind.
5. **Idle.** When its last client is gone, the helper exits. launchd starts it again on demand,
   so it uses no CPU or memory between uses.
6. **Uninstall.** `SMAppService.unregister()` (`hafen-helper service unregister`). launchd stops
   the daemon, and its routes go with its connections.

## Threat model

**Assets.** The Mac's routing table (traffic could be redirected or black-holed), the helper's root
privileges, and the availability of the Mac's network.

| Adversary | What they could try | Mitigation | Residual risk |
|---|---|---|---|
| Local process as the user (malware, another app) | Use the helper to redirect traffic | Code-signing requirement on team ID and identifier. Without a compiled-in requirement, no service at all. | A process that can inject code into a correctly signed `hafend` (hardened runtime blocks the usual ways) |
| Compromised `hafend` (correctly signed) | Route private networks into a VM | Policy: private destinations only, never over an existing interface network or foreign route, gateway only on a VM bridge, at most 64 routes, all removed on disconnect | It can still shadow a private network the Mac would otherwise reach **through the default route**, for example a corporate `10.x` behind a full-tunnel VPN without specific routes. Docker on Linux has the same effect when a bridge subnet overlaps. Hafen's default pools are `172.17–31.0.0/16` and `192.168.0.0/20` blocks. |
| Malicious guest or container | Report a fake address so the helper routes elsewhere | The gateway must lie in a VM bridge's network | It can pick another VM on the same vmnet network (another tool's `bridge<N>`) as the gateway |
| Another user on the Mac | Remove or take over routes | Routes are owned per connection, so a client cannot see, take over or remove another client's routes | Any user running a signed `hafend` may add non-conflicting routes |
| Another VM on the same vmnet network | Reach containers through our guest | – | **Already the case today, without the helper:** the guest forwards anything that arrives on `eth0` to its bridges. Follow-up: accept forwarded traffic into bridges only from the uplink gateway (the Mac), as Docker 28 limits direct routing. Needs a guest change and a rootfs rebuild, so it is not part of this prototype. |
| Parser bugs (root process) | Memory corruption through messages or kernel output | No `unsafe` in parsing (`hafen-net`), strict limits, fuzz target `route_helper` (10.2 M runs / 60 s, no findings) | FFI glue in `xpc.rs`/`system.rs` (each `unsafe` block has a `SAFETY` comment) |

Known limits of the heuristic checks: a `bridge<N>` name is all that marks a VM network, and the
crash-recovery marker (`RTF_PROTO1 | RTF_PROTO2`) could collide with other software that sets
both flags on a `bridge<N>` route.

## Localhost semantics

A route cannot help `localhost`: packets to `127.0.0.1` never leave `lo0`. The kernel ways to
forward `localhost:<port>` on macOS are a `pf` `rdr` rule on `lo0` plus `route-to` and `nat` for
traffic the Mac itself originates (to send it out of `bridge<N>` with a usable source address).
That path breaks Docker semantics and the host:

- **No bind.** Docker's `-p 8080:80` fails when the Mac already uses 8080, and nothing else on
  the Mac can take the port afterwards. A `pf` redirect binds nothing, so a Mac process on 8080
  is silently shadowed, or shadows the container. Holding a placeholder socket would keep the
  conflict check, but only alongside a firewall rule that bypasses it.
- **`-p 127.0.0.1:…` vs `0.0.0.0` vs `::`** would each need separate rules for IPv4 and IPv6 and
  for every local address, kept in sync with interface changes.
- **System state.** It needs `pf` enabled and an anchor in the system ruleset, shared with vmnet's
  own NAT anchors, Internet Sharing and VPN clients. That is a global firewall change, outside
  what the helper should do (PLAN.md 11: routes, `/etc/resolver`, CA import).

So `localhost` and LAN addresses stay on `hafend`'s forwarder. It keeps exact socket semantics
and is the documented fallback (PLAN.md 9: "user-space proxy only as a fallback"). Throughput is
in `bench/network.md`. vmnet's own port forwarding
(`vmnet_interface_add_ip_port_forwarding_rule`, and
`vmnet_network_configuration_add_port_forwarding_rule` on macOS 26) forwards from the *external*
interface, which covers LAN, not loopback. It needs a vmnet interface, so root or the
entitlement. Not evaluated beyond the SDK headers.

## What was verified (Apple Silicon, macOS 27.2, isolated `hafend`)

- Published ports, TCP and UDP, default and user-defined network: `localhost:<port>` (forwarder)
  and `<guest IP>:<port>` (DNAT) work. They work the same with `--route-helper` and no helper
  installed: `hafend` logs that the helper is unavailable and changes nothing else.
- **vmnet passes guest packets with a foreign source address.** A UDP datagram from the guest
  with source `172.31.250.9` (not its DHCP lease, not masqueraded) reached a socket on the Mac
  with that source. So replies from container IPs come back through VZ's NAT bridge without the
  entitlement.
- Without a route, `route -n get 172.17.0.2` resolves to the LAN default gateway: container IPs
  are not reachable today.
- Real XPC with code-signature pinning, in process (anonymous listener): served, refused,
  helper-not-ours, invalid requirement, rollback on client drop, missing Mach service.
- The whole server path on the live host as a normal user: real routing table snapshot, policy,
  and an `RTM_ADD` the kernel refuses with `EPERM`. The routing message layout and constants
  match the SDK (`libc::rt_msghdr`).
- `hafen-helper check` against the live table: it accepts `172.17.0.0/16` via the guest on
  `bridge101`, and refuses the LAN router, the bridge's own address, overlaps with
  `bridge101`'s network, and public networks.
- `SMAppService` status outside a bundle: `NotFound` (read-only call).

## What needs Apple or on-device privileged validation

Not done here (no `sudo`, no registration, no host changes):

| Item | Needs | How to validate |
|---|---|---|
| Mac → container IP through the route (the forward direction) | root | `sudo route -n add -net 172.17.0.0/16 <guest IP>`, then `nc <container IP> <port>` for TCP and `nc -u` for UDP, then `sudo route -n delete -net 172.17.0.0/16`. Or run `hafen-helper serve` as root from a build with a requirement, and `hafen-helper call sync <guest IP> 172.17.0.0/16`. |
| `RTM_ADD`/`RTM_DELETE` from the helper as root, marker flags visible (`netstat -rn`), crash recovery after `kill -9` | root | as above, then `hafen-helper routes` |
| `SMAppService` daemon registration, approval prompt, launch on demand, idle exit | an app bundle signed with a team identity, user approval | `hafen-helper service register` from inside `Hafen.app`, approve, `hafen-helper service status` |
| Code-signing requirement against real team-signed binaries | Developer ID or Apple Development certificate (#33) | build with `HAFEN_HELPER_CLIENT_REQUIREMENT='anchor apple generic and identifier "<hafend identifier>" and certificate leaf[subject.OU] = "<TEAM ID>"'` and the matching `HAFEN_HELPER_REQUIREMENT` |
| Behavior with VPN clients (AnyConnect, GlobalProtect, Tailscale, WireGuard) | the VPN clients | sync with the VPN up; overlapping destinations must be refused |

## Apple prerequisites (#19) and fallback

What each capability needs (not submitted; nothing was sent to Apple):

| Capability | Needs from Apple | Needed for |
|---|---|---|
| This route helper | **No entitlement.** A code signing identity with a team ID, so the peer requirement cannot be forged (Apple Developer Program membership, Developer ID Application certificate for distribution, #33). Ad hoc signing works only for local development. | directly routable container IPs |
| `com.apple.vm.networking` | Must be requested from Apple. It is a restricted entitlement, granted per team, and only works with a Developer ID certificate. The request form and the provisioning-profile details are Apple's and are not verified here. | `VZBridgedNetworkDeviceAttachment` (guest on the LAN), vmnet networks of your own (`VZVmnetNetworkDeviceAttachment`, macOS 26; the SDK header says "The vmnet framework requires an entitlement to create or configure a network"), vmnet port forwarding |

Draft justification for the request: "Hafen is an open-source container runtime for macOS. It runs
a Linux VM with Virtualization.framework and needs vmnet bridged and host networking so that
containers' published ports and addresses are reachable from the Mac and the LAN in the kernel,
without a user-space proxy. The entitlement is used only by the signed `hafend` daemon; no
other process gets it."

**Fallback if the entitlement is denied:** this is the current design and nothing is lost for v1.0
semantics:

- The VM keeps `VZNATNetworkDeviceAttachment` (no entitlement).
- `localhost` and LAN ports use `hafend`'s user-space forwarder (exact Docker socket semantics).
- The guest address uses kernel DNAT.
- Container IPs are routable from the Mac through this helper. It needs no entitlement, only the
  user's approval of the daemon.
- Without the helper (not approved, not installed), container IPs are not reachable from the Mac
  and everything else works.

Bridged mode would add the guest as its own host on the LAN. Docker semantics do not need that.

## Development

```sh
cargo nextest run -p hafen-net -p hafen-helper   # protocol, policy, XPC, live read-only checks
cargo run -p hafen-helper -- routes              # the host's IPv4 table as the helper sees it
cargo run -p hafen-helper -- check <guest IP> 172.17.0.0/16 172.18.0.0/16   # dry run
cargo run -p hafen-helper -- service status      # SMAppService (NotFound outside a bundle)
```

A local root test build (on-device validation only, never for distribution) needs a requirement
at build time, for example
`HAFEN_HELPER_CLIENT_REQUIREMENT='identifier "<Identifier>"' cargo build -p hafen-helper` with
the `Identifier=` that `codesign -dv target/debug/hafend` prints (`hafend-<hash>` after
`cargo xtask sign`). An ad hoc
identifier like this can be forged by any local process. Use it only on a test machine, and
stop the helper afterwards.
