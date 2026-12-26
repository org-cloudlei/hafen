---
title: Networking
description: Container networks, name resolution and published ports in Hafen.
---

Containers get Docker's networking: the default `bridge` network, user-defined networks with
name resolution, `host` and `none`, and ports published with `-p` and `-P`. The `docker`
commands work unchanged:

```sh
docker network create app
docker run -d --name db --network app postgres
docker run -d --name web --network app --network-alias api -p 8080:80 my-web
curl localhost:8080                      # from the Mac
docker run --rm --network app alpine wget -qO- web
```

## Networks

| Network | What the container gets |
|---|---|
| `bridge` (default) | An address in `172.17.0.0/16` on the default bridge, outbound access. No name resolution between containers, as in Docker. |
| User-defined (`docker network create`) | Its own subnet (`172.18.0.0/16`, `172.19.0.0/16`, …, then `192.168.0.0/20` blocks), outbound access, and the embedded DNS server: containers reach each other by container name, `--network-alias` and short ID. Containers on different networks cannot reach each other. |
| `host` | The VM's network, not the Mac's: the container sees the VM's interfaces. Published ports are ignored, as in Docker. |
| `none` | Only a loopback interface. |
| `container:<name>` | The network of another container. |

`docker network ls`, `inspect`, `rm`, `prune`, `connect` and `disconnect` work, as do
`--subnet`, `--gateway`, `--ip-range`, `--internal`, `--label`, `--ip`, `--mac-address`,
`--dns`, `--dns-search`, `--dns-option`, `--add-host` (also `host-gateway`) and `--hostname`.
A network with running containers cannot be removed.

Hafen sets the bridge and container interfaces to MTU 65535 by default. This lets large
IPv4 packets from the Mac reach a published port without fragmentation. The container's
default route uses at most 1500 bytes to match the VM uplink. For applications that require
a smaller interface MTU, create a network with
`docker network create -o com.docker.network.driver.mtu=1500 app-small`. This can reduce
upload throughput from the Mac.

Inside the container, `/etc/hosts`, `/etc/hostname` and `/etc/resolv.conf` are written as
Docker writes them. On user-defined networks `/etc/resolv.conf` points to the embedded DNS
server at `127.0.0.11`, which answers container names and forwards everything else to the
VM's resolver.

## Published ports

`-p 8080:80`, `-p 127.0.0.1:8080:80`, `-p 53:53/udp`, port ranges and `-P` (every exposed port
on a free port) work for TCP and UDP. `docker port` and `docker ps` show the bindings.

A published port is reachable from the Mac in two ways:

- **`localhost:<port>`** (or the address given with `-p ip:…`, also from other machines when
  bound to all addresses, as in Docker): `hafend` listens on the Mac and forwards each
  connection to the VM.
- **The VM's address**, e.g. `192.168.64.5:<port>`: the VM forwards it to the container in its
  kernel (nftables), without any process in between.

Containers with `--network host` share the VM's network, so for them the VM is the Docker
host: `localhost:<port>`, `127.0.0.1:<port>` and the VM's own addresses reach published ports,
as on a Linux Docker host. The VM translates its own connections as well as incoming ones, and
the bridges accept the loopback source of these connections (`route_localnet`, masqueraded to
the bridge's address). A guard rule drops every packet to `127.0.0.0/8` that does not come from
the VM's own loopback interface, so containers on a bridge cannot reach services that listen
only on the VM's loopback. This works for IPv4; `[::1]` does not reach published ports.
Inside the VM a published port answers on all of the VM's addresses, whatever host address
`-p ip:…` names on the Mac. If two host addresses publish the same port number, the VM forwards
the second one on another free port, so `localhost:<port>` inside the VM reaches only the first.

Inside the VM the forwarding is always done by the kernel. On the Mac, `localhost` and LAN
addresses go through `hafend`: only a process listening on the port gives Docker's behavior
(a port taken on the Mac fails the start, `-p 127.0.0.1:…` binds only loopback). See the
published-port measurements in
[`bench/network.md`](https://github.com/org-cloudlei/hafen/blob/main/bench/network.md).

By default `hafend` copies these connections on its main thread. Two experimental options
use more threads, and both are off by default:

- `hafend --forward-threads <n>` (or `HAFEN_FORWARD_THREADS`) copies every connection on `n`
  threads instead, each socket of a connection on its own.
- `hafend --forward-offload <n>` (or `HAFEN_FORWARD_OFFLOAD`) keeps each connection on the main
  thread until a large download (container to Mac) backs up behind that copy. Only then does it
  move the connection, with both directions, to `n` threads. Uploads, short and interactive
  connections stay on the main thread, and the threads run only while a moved connection does.

The two options cannot be combined. For measurements, `--forward-offload` also reads
`HAFEN_FORWARD_ENGINE` (`pool` or `blocking`, threads of the connection's own),
`HAFEN_FORWARD_CHUNK_KIB`, `HAFEN_FORWARD_UP_CHUNK_KIB`, `HAFEN_FORWARD_CHUNKS` and
`HAFEN_FORWARD_OFFLOAD_AFTER_KIB`; their bounds, including the memory limits per connection and
for all connections, are in `bench/network.md`.

`hafend --experimental-threaded-napi` (or `HAFEN_EXPERIMENTAL_THREADED_NAPI=1`) is a measurement
switch for uploads into the VM, also off by default. The guest then processes its network
device's received packets in kernel threads instead of on the virtual CPU that takes the device's
interrupt. The guest's console log records whether the switch took effect. Whether it helps on
a Mac has not been measured yet (`bench/network.md`).

## Legacy links

`docker run --link name[:alias]` works on the default `bridge` network as in Docker. The linking
container gets a line for the linked one in its `/etc/hosts` (alias, hostname and name) and the
`ALIAS_NAME`, `ALIAS_PORT…` and `ALIAS_ENV_…` variables, also in `docker exec`. The linked
container must be running when the linking one starts. `docker ps` shows the extra name
`linking/alias`, `docker inspect` lists the links in `HostConfig.Links`, and `docker rm --link`
removes one. When a linked container restarts with another address, the `/etc/hosts` of running
containers that link to it follows; their variables keep the old address until they restart.
New setups should use a user-defined network instead.

## Container IPs from the Mac (experimental)

On Linux, the Docker host reaches its containers by their IP address. In Hafen this needs a
route on the Mac to each container network through the VM, which only a privileged helper can
add. A prototype exists (`hafen-helper`, started with `hafend --route-helper`) but is not
installed by default and needs your approval in System Settings once it is. Without it, container
IPs are not reachable from the Mac; published ports work either way. Design, security model and
status:
[`crates/hafen-helper/README.md`](https://github.com/org-cloudlei/hafen/blob/main/crates/hafen-helper/README.md).

## Not supported yet

- IPv6 on container networks (`--ipv6`, IPv6 subnets and addresses).
- Network drivers other than `bridge` (`overlay`, `macvlan`, `ipvlan`, plugins) and IPAM
  drivers.
- `--link` on a user-defined network: the option is accepted, but the alias does not resolve;
  containers on such a network reach each other by name.
- `com.docker.network.bridge.enable_icc=false`.
- SCTP ports.
- Networks are kept in `hafend`'s memory and are lost when it restarts, like containers.
