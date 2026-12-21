//! The bridge networks' system calls (Linux only): [`LinuxNet`] implements
//! [`NetSystem`] with rtnetlink ([`crate::rtnetlink`]), network namespaces bind-mounted under
//! [`NETNS_DIR`], the container files under [`CONTAINER_FILES_DIR`], the `ip hafen_net` nftables
//! table ([`crate::nftables::networks_batch`]) and the embedded DNS server
//! ([`crate::dns_server`]).
//!
//! A network namespace is created by a short-lived thread that `unshare`s its network namespace
//! and bind-mounts `/proc/thread-self/ns/net` onto a file, as `ip netns add` does; work inside a
//! namespace (addresses, routes, the DNS listeners) runs on a thread that `setns`es into it, so
//! PID 1's own thread never changes namespaces. Every rtnetlink request opens its own socket in
//! the right namespace and waits for the acknowledgement; nothing runs while idle.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::thread;
use std::time::Duration;

use hafen_guest_api::{CONTAINER_FILES_DIR, EMBEDDED_DNS_ADDRESS, NETNS_DIR, netns_path};
use nix::errno::Errno;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::net::if_::if_nametoindex;
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::socket::{
    AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, bind, recv, send,
    setsockopt, socket, sockopt,
};
use nix::sys::time::TimeVal;
use tracing::{debug, info, warn};

use crate::bridge::{Bridge, DefaultRoute, Endpoint, Files, NetSystem};
use crate::dns;
use crate::dns_server::DnsServer;
use crate::nftables::{self, Reply};
use crate::ports::Family;
use crate::rtnetlink::{self, Peer};

/// Upper bound for one rtnetlink request; the kernel answers within microseconds.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// [`NetSystem`] on the guest kernel.
#[derive(Debug)]
pub struct LinuxNet {
    dns: Option<DnsServer>,
    nft_seq: u32,
}

impl LinuxNet {
    /// Starts the embedded DNS server thread (its failure only disables the embedded DNS).
    #[must_use]
    pub fn new() -> Self {
        let dns = DnsServer::start()
            .inspect_err(|error| warn!(%error, "cannot start the embedded DNS server"))
            .ok();
        Self { dns, nft_seq: 0 }
    }
}

impl Default for LinuxNet {
    fn default() -> Self {
        Self::new()
    }
}

/// A `NETLINK_ROUTE` socket in the namespace of the thread that opened it.
struct Route {
    fd: OwnedFd,
    seq: u32,
}

impl Route {
    fn open() -> io::Result<Self> {
        let fd = socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC,
            SockProtocol::NetlinkRoute,
        )?;
        bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0))?;
        let timeout = TimeVal::new(
            i64::try_from(REPLY_TIMEOUT.as_secs()).unwrap_or(i64::MAX),
            0,
        );
        setsockopt(&fd, sockopt::ReceiveTimeout, &timeout)?;
        Ok(Self { fd, seq: 0 })
    }

    /// Sends the message `build` makes for the next sequence number and waits for its
    /// acknowledgement.
    fn call(&mut self, build: impl FnOnce(u32) -> Vec<u8>) -> io::Result<()> {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let message = build(seq);
        let raw = self.fd.as_raw_fd();
        let sent = send(raw, &message, MsgFlags::empty())?;
        if sent != message.len() {
            return Err(io::Error::other("short netlink send"));
        }
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            let n = match recv(raw, &mut buf, MsgFlags::empty()) {
                Ok(n) => n,
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no reply from rtnetlink",
                    ));
                }
                Err(error) => return Err(error.into()),
            };
            for reply in nftables::parse_replies(&buf[..n]) {
                if let Reply::Ack { seq: acked, errno } = reply
                    && acked == seq
                {
                    return if errno == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::from_raw_os_error(errno))
                    };
                }
            }
        }
    }
}

/// The index of interface `name` in the calling thread's namespace.
fn index(name: &str) -> io::Result<u32> {
    if_nametoindex(name).map_err(|error| io::Error::other(format!("interface {name}: {error}")))
}

/// Runs `work` on a thread inside the network namespace at `path`.
fn in_namespace<T: Send>(path: &str, work: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
    let namespace = File::open(path)?;
    thread::scope(|scope| {
        scope
            .spawn(move || {
                setns(&namespace, CloneFlags::CLONE_NEWNET)
                    .map_err(|error| io::Error::other(format!("entering {path}: {error}")))?;
                work()
            })
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("network namespace thread panicked")))
    })
}

fn text(what: &str, error: &io::Error) -> String {
    format!("{what}: {error}")
}

impl NetSystem for LinuxNet {
    fn create_bridge(&mut self, bridge: &Bridge) -> Result<(), String> {
        let what = format!("creating bridge {}", bridge.name);
        let mut route = Route::open().map_err(|e| text(&what, &e))?;
        // A bridge left over under the same name (none exist at boot) is replaced.
        match route.call(|seq| rtnetlink::new_bridge(seq, &bridge.name, bridge.mtu)) {
            Err(error) if error.raw_os_error() == Some(nix::libc::EEXIST) => {
                route
                    .call(|seq| rtnetlink::delete_link(seq, &bridge.name))
                    .map_err(|e| text(&what, &e))?;
                route
                    .call(|seq| rtnetlink::new_bridge(seq, &bridge.name, bridge.mtu))
                    .map_err(|e| text(&what, &e))?;
            }
            result => result.map_err(|e| text(&what, &e))?,
        }
        let index = index(&bridge.name).map_err(|e| text(&what, &e))?;
        route
            .call(|seq| rtnetlink::add_address(seq, index, bridge.gateway, bridge.subnet.prefix))
            .and_then(|()| route.call(|seq| rtnetlink::set_up(seq, index)))
            .map_err(|e| text(&what, &e))?;
        info!(bridge = %bridge.name, subnet = %bridge.subnet, gateway = %bridge.gateway, "network created");
        Ok(())
    }

    fn delete_bridge(&mut self, name: &str) -> Result<(), String> {
        let what = format!("deleting bridge {name}");
        let mut route = Route::open().map_err(|e| text(&what, &e))?;
        match route.call(|seq| rtnetlink::delete_link(seq, name)) {
            Err(error) if error.raw_os_error() == Some(nix::libc::ENODEV) => Ok(()),
            result => result.map_err(|e| text(&what, &e)),
        }?;
        info!(bridge = %name, "network deleted");
        Ok(())
    }

    fn apply_rules(&mut self, bridges: &[Bridge]) -> Result<(), String> {
        if !bridges.is_empty() {
            crate::netlink::enable_forwarding(Family::Ipv4);
        }
        let (batch, last) = nftables::networks_batch(bridges, self.nft_seq);
        self.nft_seq = last.wrapping_add(2);
        debug!(ruleset = %nftables::render_networks(bridges), "applying network rules");
        crate::netlink::apply_batch(&batch, last)
            .map_err(|error| format!("applying the network rules: {error}"))?;
        // Only now that the loopback guard is in place: bridges accept the loopback source of
        // connections from the guest to published ports (Docker's hairpin without the proxy).
        let loopback: Vec<&str> = nftables::loopback_bridges(bridges)
            .map(|b| b.name.as_str())
            .collect();
        for bridge in bridges {
            let on = loopback.contains(&bridge.name.as_str());
            crate::netlink::set_route_localnet(&bridge.name, on)
                .map_err(|error| format!("route_localnet of bridge {}: {error}", bridge.name))?;
        }
        Ok(())
    }

    fn create_namespace(&mut self, id: &str) -> Result<(), String> {
        let path = netns_path(id);
        let what = format!("creating network namespace {path}");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(NETNS_DIR)
            .map_err(|e| text(&what, &e))?;
        File::create(&path).map_err(|e| text(&what, &e))?;
        let created = thread::scope(|scope| {
            scope
                .spawn(|| -> io::Result<()> {
                    unshare(CloneFlags::CLONE_NEWNET)?;
                    // `lo` (127.0.0.1/8, ::1) for the container and the embedded DNS server.
                    let mut route = Route::open()?;
                    let lo = index("lo")?;
                    route.call(|seq| rtnetlink::set_up(seq, lo))?;
                    mount(
                        Some("/proc/thread-self/ns/net"),
                        path.as_str(),
                        None::<&str>,
                        MsFlags::MS_BIND,
                        None::<&str>,
                    )?;
                    Ok(())
                })
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("namespace thread panicked")))
        });
        if let Err(error) = created {
            let _ = fs::remove_file(&path);
            return Err(text(&what, &error));
        }
        debug!(path, "network namespace created");
        Ok(())
    }

    fn delete_namespace(&mut self, id: &str) -> Result<(), String> {
        let path = netns_path(id);
        // The namespace itself goes away with the last process and socket in it.
        match umount2(path.as_str(), MntFlags::MNT_DETACH) {
            Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => {}
            Err(error) => return Err(format!("unmounting {path}: {error}")),
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(text(&format!("removing {path}"), &error)),
        }
    }

    fn add_endpoint(
        &mut self,
        id: &str,
        host_veth: &str,
        endpoint: &Endpoint,
        bridge: &Bridge,
    ) -> Result<(), String> {
        let path = netns_path(id);
        let what = format!(
            "connecting {} ({host_veth}) to {}",
            endpoint.interface, bridge.name
        );
        let namespace = File::open(&path).map_err(|e| text(&what, &e))?;
        let mut route = Route::open().map_err(|e| text(&what, &e))?;
        let master = index(&bridge.name).map_err(|e| text(&what, &e))?;
        let peer = Peer {
            name: &endpoint.interface,
            mac: endpoint.mac,
            netns_fd: u32::try_from(namespace.as_raw_fd()).map_err(|_| what.clone())?,
        };
        let create = |route: &mut Route| {
            route.call(|seq| rtnetlink::new_veth(seq, host_veth, master, bridge.mtu, peer))
        };
        match create(&mut route) {
            // Left over from an attempt that failed half-way: replace it.
            Err(error) if error.raw_os_error() == Some(nix::libc::EEXIST) => {
                let _ = route.call(|seq| rtnetlink::delete_link(seq, host_veth));
                create(&mut route)
            }
            result => result,
        }
        .map_err(|e| text(&what, &e))?;
        let configured = index(host_veth)
            .and_then(|host| route.call(|seq| rtnetlink::set_up(seq, host)))
            .and_then(|()| {
                in_namespace(&path, || {
                    let mut route = Route::open()?;
                    let inner = index(&endpoint.interface)?;
                    route.call(|seq| {
                        rtnetlink::add_address(seq, inner, endpoint.address, endpoint.prefix)
                    })?;
                    route.call(|seq| rtnetlink::set_up(seq, inner))
                })
            });
        if let Err(error) = configured {
            let _ = route.call(|seq| rtnetlink::delete_link(seq, host_veth));
            return Err(text(&what, &error));
        }
        debug!(container = %id, interface = %endpoint.interface, veth = host_veth, address = %endpoint.address, "endpoint added");
        Ok(())
    }

    fn remove_endpoint(&mut self, host_veth: &str) -> Result<(), String> {
        let what = format!("removing {host_veth}");
        let mut route = Route::open().map_err(|e| text(&what, &e))?;
        match route.call(|seq| rtnetlink::delete_link(seq, host_veth)) {
            Err(error) if error.raw_os_error() == Some(nix::libc::ENODEV) => Ok(()),
            result => result.map_err(|e| text(&what, &e)),
        }
    }

    fn set_default_route(&mut self, id: &str, route: Option<&DefaultRoute>) -> Result<(), String> {
        in_namespace(&netns_path(id), || {
            let mut socket = Route::open()?;
            match route {
                Some(route) => {
                    let index = index(&route.interface)?;
                    socket.call(|seq| {
                        rtnetlink::replace_default_route(seq, route.gateway, index, route.mtu)
                    })
                }
                None => match socket.call(rtnetlink::delete_default_route) {
                    Err(error) if error.raw_os_error() == Some(nix::libc::ESRCH) => Ok(()),
                    result => result,
                },
            }
        })
        .map_err(|e| text("setting the default route", &e))
    }

    fn write_files(&mut self, id: &str, files: &Files) -> Result<(), String> {
        let dir = Path::new(CONTAINER_FILES_DIR).join(id);
        let what = format!("writing {}", dir.display());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&dir)
            .map_err(|e| text(&what, &e))?;
        for (name, content) in files.entries() {
            // In place, not by rename: the file is bind-mounted into the running container.
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .open(dir.join(name))
                .and_then(|mut file| file.write_all(content.as_bytes()))
                .map_err(|e| text(&format!("{what}/{name}"), &e))?;
        }
        Ok(())
    }

    fn remove_files(&mut self, id: &str) -> Result<(), String> {
        let dir = Path::new(CONTAINER_FILES_DIR).join(id);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(text(&format!("removing {}", dir.display()), &error)),
        }
    }

    fn start_dns(&mut self, id: &str) -> Result<(), String> {
        let Some(dns) = &self.dns else {
            return Err("the embedded DNS server is not running".into());
        };
        let address = SocketAddr::new(
            EMBEDDED_DNS_ADDRESS
                .parse()
                .expect("EMBEDDED_DNS_ADDRESS is an IP address"),
            dns::PORT,
        );
        let (udp, tcp) = in_namespace(&netns_path(id), || {
            let udp = UdpSocket::bind(address)?;
            let tcp = TcpListener::bind(address)?;
            udp.set_nonblocking(true)?;
            tcp.set_nonblocking(true)?;
            Ok((udp, tcp))
        })
        .map_err(|e| text(&format!("listening on {address}"), &e))?;
        dns.listen(id, udp, tcp);
        Ok(())
    }

    fn stop_dns(&mut self, id: &str) {
        if let Some(dns) = &self.dns {
            dns.stop(id);
        }
    }

    fn update_dns(&mut self, table: dns::Table) {
        if let Some(dns) = &self.dns {
            dns.update(table);
        }
    }
}
