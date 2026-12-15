//! The benchmark protocol between the host (`crates/hafen-vmm/benches/net`) and the guest
//! server, the same on vsock and TCP.
//!
//! Every connection starts with one [`HEADER_LEN`]-byte header from the host: a command byte
//! followed by a 64-bit big-endian argument. Then:
//!
//! | Command | Host | Guest |
//! |---|---|---|
//! | [`Command::Info`] | reads one line | waits until the network is configured, answers `ok <IPv4 address>\n` or `error <reason>\n` |
//! | [`Command::Sink`] | sends `n` bytes (the argument) | reads `n` bytes (or to end of stream), answers the count it read (8 bytes, big-endian) |
//! | [`Command::Source`] | reads `n` bytes | sends `n` bytes (the argument), then closes |
//!
//! The sink's answer tells the host that the guest has received everything, so a host → guest
//! transfer is timed until the data has arrived, not until it sits in a socket buffer.

use std::net::Ipv4Addr;

/// The vsock port and the TCP port the guest listens on.
pub const PORT: u16 = 5201;

/// Length of the command header.
pub const HEADER_LEN: usize = 9;

/// What the host asks for on a new connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Report the guest's IPv4 address once DHCP has configured it.
    Info,
    /// Read this many bytes from the host and answer the count.
    Sink(u64),
    /// Send this many bytes to the host.
    Source(u64),
}

impl Command {
    /// The header that starts a connection.
    #[must_use]
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let (kind, argument) = match self {
            Self::Info => (b'I', 0),
            Self::Sink(bytes) => (b'R', bytes),
            Self::Source(bytes) => (b'S', bytes),
        };
        let mut header = [0; HEADER_LEN];
        header[0] = kind;
        header[1..].copy_from_slice(&argument.to_be_bytes());
        header
    }

    /// Parses a header; `None` for an unknown command byte.
    #[must_use]
    pub fn decode(header: &[u8; HEADER_LEN]) -> Option<Self> {
        let mut argument = [0; 8];
        argument.copy_from_slice(&header[1..]);
        let argument = u64::from_be_bytes(argument);
        match header[0] {
            b'I' => Some(Self::Info),
            b'R' => Some(Self::Sink(argument)),
            b'S' => Some(Self::Source(argument)),
            _ => None,
        }
    }
}

/// The guest's answer to [`Command::Info`], without the newline.
#[must_use]
pub fn info_reply(address: &Result<Ipv4Addr, String>) -> String {
    match address {
        Ok(address) => format!("ok {address}"),
        // One line, whatever the error says.
        Err(reason) => format!("error {}", reason.replace('\n', " ")),
    }
}

/// Parses the guest's answer to [`Command::Info`].
///
/// # Errors
///
/// The guest's reason if it reported an error, or a description of a malformed line.
pub fn parse_info_reply(line: &str) -> Result<Ipv4Addr, String> {
    let line = line.trim_end();
    if let Some(address) = line.strip_prefix("ok ") {
        address
            .parse()
            .map_err(|_| format!("invalid address in the guest's answer: {line:?}"))
    } else if let Some(reason) = line.strip_prefix("error ") {
        Err(reason.to_owned())
    } else {
        Err(format!("unexpected answer from the guest: {line:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip() {
        for command in [
            Command::Info,
            Command::Sink(1 << 30),
            Command::Source(0),
            Command::Source(u64::MAX),
        ] {
            assert_eq!(Command::decode(&command.encode()), Some(command));
        }
        assert_eq!(
            Command::Source(0x0102_0304_0506_0708).encode(),
            [b'S', 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(Command::decode(&[b'X'; HEADER_LEN]), None);
    }

    #[test]
    fn info_reply_round_trips() {
        let address = Ok(Ipv4Addr::new(192, 168, 64, 5));
        assert_eq!(info_reply(&address), "ok 192.168.64.5");
        assert_eq!(parse_info_reply("ok 192.168.64.5\n"), address);

        let error = info_reply(&Err("no DHCP\noffer".into()));
        assert_eq!(error, "error no DHCP offer");
        assert_eq!(parse_info_reply(&error), Err("no DHCP offer".into()));

        assert!(parse_info_reply("ok nonsense").is_err());
        assert!(parse_info_reply("").is_err());
    }
}
