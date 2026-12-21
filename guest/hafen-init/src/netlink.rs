//! Applies the published-port ruleset to the kernel over nfnetlink (Linux only).
//!
//! The encoding is pure and lives in [`crate::nftables`]; this module only owns the socket.
//! Every apply opens a fresh `NETLINK_NETFILTER` socket, sends one batch and waits for the
//! acknowledgement of its last message, so no state is kept between applies and nothing runs
//! while idle.

use std::fs;
use std::io;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::socket::{
    AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, bind, recv, send,
    setsockopt, socket, sockopt,
};
use nix::sys::time::TimeVal;
use tracing::{debug, warn};

use crate::nftables::{self, Reply};
use crate::ports::{Family, Firewall, Mapping};

/// Upper bound for one apply. The kernel answers within microseconds; this only keeps PID 1
/// from hanging if it never does.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// [`Firewall`] backed by `nf_tables`.
#[derive(Debug, Default)]
pub struct NftFirewall {
    seq: u32,
}

impl NftFirewall {
    /// A firewall that has applied nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Firewall for NftFirewall {
    fn apply(&mut self, mappings: &[Mapping]) -> Result<(), String> {
        // DNAT to a container address means forwarding between interfaces.
        for family in [Family::Ipv4, Family::Ipv6] {
            if mappings.iter().any(|m| m.family() == family) {
                enable_forwarding(family);
            }
        }
        let (batch, last) = nftables::batch(mappings, self.seq);
        self.seq = last.wrapping_add(2);
        debug!(ruleset = %nftables::render(mappings), "applying port mappings");
        apply_batch(&batch, last).map_err(|error| error.to_string())
    }
}

/// Sends `batch` and waits for the reply to the message with sequence number `last`.
///
/// # Errors
///
/// The first error the kernel reported for any message of the batch (the kernel then discarded
/// the whole batch), or a socket error.
pub fn apply_batch(batch: &[u8], last: u32) -> io::Result<()> {
    let fd = socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkNetFilter,
    )?;
    bind(
        std::os::fd::AsRawFd::as_raw_fd(&fd),
        &NetlinkAddr::new(0, 0),
    )?;
    let timeout = TimeVal::new(
        i64::try_from(REPLY_TIMEOUT.as_secs()).unwrap_or(i64::MAX),
        0,
    );
    setsockopt(&fd, sockopt::ReceiveTimeout, &timeout)?;
    // The default send buffer (~200 KiB) limits a batch to a few hundred rules. PID 1 runs as
    // root, so it may raise the limit.
    let wanted = batch.len().saturating_mul(2).max(1 << 16);
    if let Err(error) = setsockopt(&fd, sockopt::SndBufForce, &wanted) {
        debug!(%error, "cannot raise the netlink send buffer");
    }

    let raw = std::os::fd::AsRawFd::as_raw_fd(&fd);
    let sent = send(raw, batch, MsgFlags::empty())?;
    if sent != batch.len() {
        return Err(io::Error::other(format!(
            "netlink accepted {sent} of {} bytes",
            batch.len()
        )));
    }

    let mut first_error = None;
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = match recv(raw, &mut buf, MsgFlags::empty()) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            // Errors for earlier messages arrived, but no reply for the last one.
            Err(Errno::EAGAIN) if first_error.is_some() => break,
            Err(Errno::EAGAIN) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no reply from nf_tables",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let mut done = false;
        for reply in nftables::parse_replies(&buf[..n]) {
            if let Reply::Ack { seq, errno } = reply {
                if errno != 0 {
                    warn!(seq, errno, "nf_tables rejected a message");
                    first_error.get_or_insert(errno);
                }
                done |= seq == last;
            }
        }
        if done {
            break;
        }
    }
    match first_error {
        None => Ok(()),
        Some(errno) => Err(io::Error::from_raw_os_error(errno)),
    }
}

/// Turns on IP forwarding for `family`. Failures are logged: DNAT rules still load, and the
/// error is visible when traffic does not arrive.
pub(crate) fn enable_forwarding(family: Family) {
    let path = match family {
        Family::Ipv4 => "/proc/sys/net/ipv4/ip_forward",
        Family::Ipv6 => "/proc/sys/net/ipv6/conf/all/forwarding",
    };
    if fs::read_to_string(path).is_ok_and(|value| value.trim() == "1") {
        return;
    }
    if let Err(error) = fs::write(path, "1") {
        warn!(path, %error, "cannot enable IP forwarding");
    }
}

/// Sets `net.ipv4.conf.<interface>.route_localnet`: whether `interface` routes packets with a
/// loopback source or destination. Writes nothing if the value is already right.
///
/// # Errors
///
/// The interface does not exist, or the sysctl cannot be written.
pub fn set_route_localnet(interface: &str, on: bool) -> io::Result<()> {
    if matches!(interface, "" | "." | "..") || interface.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid interface name {interface:?}"),
        ));
    }
    let path = format!("/proc/sys/net/ipv4/conf/{interface}/route_localnet");
    let value = if on { "1" } else { "0" };
    if fs::read_to_string(&path)?.trim() == value {
        return Ok(());
    }
    fs::write(&path, value)
}
