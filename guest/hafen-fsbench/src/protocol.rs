//! The line protocol between the host (`crates/hafen-vmm/benches/fs`, `tests/boot.rs`) and the
//! guest server.
//!
//! Every connection carries one request: the host sends one line, the guest answers with one
//! line (`ok …` or `error <reason>`). The path is always the rest of the line, so it may contain
//! spaces.
//!
//! | Request | Guest |
//! |---|---|
//! | `read cold <path>` | syncs and drops the guest's page, dentry and inode caches, then reads the file to its end; `ok <bytes> <nanoseconds> <checksum>` |
//! | `read warm <path>` | the same without dropping the caches |
//! | `workload <packages> <seed> <threads> <dir>` | runs [`crate::workload`] in `<dir>`; `ok <extract ns> <resolve ns> <scan ns> <files> <bytes>` |
//! | `stat <count> <path>` | `stat`s the path `count` times in a row (it may not exist); `ok <nanoseconds> <found>` |
//! | `watch <timeout ms> <dir>` | adds an inotify watch on `<dir>`, answers `ready`, then `ok <mask> <name>` for the first event or `error timeout` |
//!
//! The checksum is FNV-1a over the content, so the host can check what the guest read.

use std::time::Duration;

use crate::workload::{Timings, Workload};

/// The vsock port the guest listens on.
pub const PORT: u32 = 5202;

/// Which caches a read starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caches {
    /// The guest drops its caches first: data comes from the host (whose cache may be warm).
    Cold,
    /// The guest keeps its caches.
    Warm,
}

/// What the host asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Read a file to its end.
    Read {
        /// The guest's caches before the read.
        caches: Caches,
        /// Absolute guest path.
        path: String,
    },
    /// Run the many-small-files workload.
    Workload {
        /// Its parameters.
        workload: Workload,
        /// Empty or missing directory to run it in.
        dir: String,
    },
    /// `stat` one path again and again: the cost of a metadata lookup, and whether the guest
    /// caches it (or, for a missing path, caches the negative lookup).
    Stat {
        /// How many `stat` calls.
        count: u32,
        /// Absolute guest path.
        path: String,
    },
    /// Wait for the first inotify event in a directory.
    Watch {
        /// How long to wait.
        timeout: Duration,
        /// The watched directory.
        dir: String,
    },
}

impl Request {
    /// The request line, without the newline.
    #[must_use]
    pub fn encode(&self) -> String {
        match self {
            Self::Read { caches, path } => {
                let caches = match caches {
                    Caches::Cold => "cold",
                    Caches::Warm => "warm",
                };
                format!("read {caches} {path}")
            }
            Self::Workload { workload, dir } => {
                format!(
                    "workload {} {} {} {dir}",
                    workload.packages, workload.seed, workload.threads
                )
            }
            Self::Stat { count, path } => format!("stat {count} {path}"),
            Self::Watch { timeout, dir } => format!("watch {} {dir}", timeout.as_millis()),
        }
    }

    /// Parses a request line (a trailing newline is ignored).
    ///
    /// # Errors
    ///
    /// A description of what is malformed.
    pub fn decode(line: &str) -> Result<Self, String> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let mut parts = line.splitn(2, ' ');
        let command = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default();
        let (argument, path) = rest.split_once(' ').unwrap_or((rest, ""));
        let path = path.to_owned();
        if path.is_empty() {
            return Err(format!("no path in {line:?}"));
        }
        match command {
            "read" => {
                let caches = match argument {
                    "cold" => Caches::Cold,
                    "warm" => Caches::Warm,
                    other => return Err(format!("unknown cache mode {other:?}")),
                };
                Ok(Self::Read { caches, path })
            }
            "workload" => {
                let packages = argument
                    .parse()
                    .map_err(|_| format!("invalid package count {argument:?}"))?;
                let mut fields = path.splitn(3, ' ');
                let (Some(seed), Some(threads), Some(dir)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    return Err(format!("no directory in {line:?}"));
                };
                let seed = seed.parse().map_err(|_| format!("invalid seed {seed:?}"))?;
                let threads = threads
                    .parse()
                    .map_err(|_| format!("invalid thread count {threads:?}"))?;
                Ok(Self::Workload {
                    workload: Workload {
                        packages,
                        seed,
                        threads,
                    },
                    dir: dir.to_owned(),
                })
            }
            "stat" => {
                let count = argument
                    .parse()
                    .map_err(|_| format!("invalid count {argument:?}"))?;
                Ok(Self::Stat { count, path })
            }
            "watch" => {
                let millis = argument
                    .parse()
                    .map_err(|_| format!("invalid timeout {argument:?}"))?;
                Ok(Self::Watch {
                    timeout: Duration::from_millis(millis),
                    dir: path,
                })
            }
            other => Err(format!("unknown command {other:?}")),
        }
    }
}

/// The guest's answer to a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadReply {
    /// Bytes read.
    pub bytes: u64,
    /// Time from `open` to the end of the last read.
    pub elapsed: Duration,
    /// [`fnv1a`] of the content.
    pub checksum: u64,
}

/// The guest's answer to an inotify watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchReply {
    /// The event mask (`IN_*` bits).
    pub mask: u32,
    /// The name inside the watched directory, empty for the directory itself.
    pub name: String,
}

/// `IN_ATTRIB` (metadata changed), the event the `FSEvents` → inotify bridge raises.
pub const IN_ATTRIB: u32 = 0x0000_0004;

/// The read reply line.
#[must_use]
pub fn read_reply(reply: &ReadReply) -> String {
    format!(
        "ok {} {} {}",
        reply.bytes,
        reply.elapsed.as_nanos(),
        reply.checksum
    )
}

/// The workload reply line.
#[must_use]
pub fn workload_reply(timings: &Timings) -> String {
    format!(
        "ok {} {} {} {} {}",
        timings.extract.as_nanos(),
        timings.resolve.as_nanos(),
        timings.scan.as_nanos(),
        timings.files,
        timings.bytes
    )
}

/// The guest's answer to a stat loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatReply {
    /// Time for all calls.
    pub elapsed: Duration,
    /// Calls that found the path.
    pub found: u32,
}

/// The stat reply line.
#[must_use]
pub fn stat_reply(reply: &StatReply) -> String {
    format!("ok {} {}", reply.elapsed.as_nanos(), reply.found)
}

/// Parses a stat reply.
///
/// # Errors
///
/// The guest's reason, or a description of a malformed line.
pub fn parse_stat_reply(line: &str) -> Result<StatReply, String> {
    let [nanos, found] = numbers(ok_fields(line)?)?;
    Ok(StatReply {
        elapsed: duration(nanos),
        found: u32::try_from(found).map_err(|_| format!("invalid count {found}"))?,
    })
}

/// The watch reply line.
#[must_use]
pub fn watch_reply(reply: &WatchReply) -> String {
    format!("ok {} {}", reply.mask, reply.name)
}

/// An error reply line (one line, whatever the error says).
#[must_use]
pub fn error_reply(reason: &str) -> String {
    format!("error {}", reason.replace('\n', " "))
}

/// The fields after `ok`, or the guest's error.
fn ok_fields(line: &str) -> Result<&str, String> {
    let line = line.trim_end_matches('\n');
    if let Some(fields) = line.strip_prefix("ok ") {
        Ok(fields)
    } else if let Some(reason) = line.strip_prefix("error ") {
        Err(reason.to_owned())
    } else {
        Err(format!("unexpected answer from the guest: {line:?}"))
    }
}

fn numbers<const N: usize>(fields: &str) -> Result<[u64; N], String> {
    let parsed: Vec<u64> = fields
        .split(' ')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("invalid numbers {fields:?}"))?;
    parsed
        .try_into()
        .map_err(|_| format!("expected {N} numbers in {fields:?}"))
}

fn duration(nanos: u64) -> Duration {
    Duration::from_nanos(nanos)
}

/// Parses a read reply.
///
/// # Errors
///
/// The guest's reason, or a description of a malformed line.
pub fn parse_read_reply(line: &str) -> Result<ReadReply, String> {
    let [bytes, nanos, checksum] = numbers(ok_fields(line)?)?;
    Ok(ReadReply {
        bytes,
        elapsed: duration(nanos),
        checksum,
    })
}

/// Parses a workload reply.
///
/// # Errors
///
/// The guest's reason, or a description of a malformed line.
pub fn parse_workload_reply(line: &str) -> Result<Timings, String> {
    let [extract, resolve, scan, files, bytes] = numbers(ok_fields(line)?)?;
    Ok(Timings {
        extract: duration(extract),
        resolve: duration(resolve),
        scan: duration(scan),
        files,
        bytes,
    })
}

/// Parses a watch reply (after `ready`).
///
/// # Errors
///
/// The guest's reason (`timeout` if nothing happened), or a description of a malformed line.
pub fn parse_watch_reply(line: &str) -> Result<WatchReply, String> {
    let fields = ok_fields(line)?;
    let (mask, name) = fields.split_once(' ').unwrap_or((fields, ""));
    Ok(WatchReply {
        mask: mask.parse().map_err(|_| format!("invalid mask {mask:?}"))?,
        name: name.to_owned(),
    })
}

/// 64-bit FNV-1a, continued from `hash` (start with [`FNV_OFFSET`]).
#[must_use]
pub fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// FNV-1a's initial value.
pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        let requests = [
            Request::Read {
                caches: Caches::Cold,
                path: "/Users/me/big file.bin".into(),
            },
            Request::Read {
                caches: Caches::Warm,
                path: "/x".into(),
            },
            Request::Workload {
                workload: Workload {
                    packages: 300,
                    seed: 7,
                    threads: 4,
                },
                dir: "/Users/me/node modules".into(),
            },
            Request::Stat {
                count: 10_000,
                path: "/Users/me/missing file".into(),
            },
            Request::Watch {
                timeout: Duration::from_millis(1500),
                dir: "/Users/me/app".into(),
            },
        ];
        for request in requests {
            let line = request.encode();
            assert_eq!(Request::decode(&format!("{line}\n")), Ok(request), "{line}");
        }
    }

    #[test]
    fn rejects_malformed_requests() {
        for line in [
            "",
            "read cold",
            "read hot /x",
            "workload x 1 /d",
            "workload 1 /d",
            "workload 1 2 /d",
            "workload 1 x 4 /d",
            "workload 1 2 x /d",
            "watch soon /d",
            "stat many /x",
            "delete /x",
        ] {
            assert!(Request::decode(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn replies_round_trip() {
        let read = ReadReply {
            bytes: 1 << 30,
            elapsed: Duration::from_nanos(412_345_678),
            checksum: u64::MAX,
        };
        assert_eq!(parse_read_reply(&read_reply(&read)), Ok(read));

        let timings = Timings {
            extract: Duration::from_millis(1200),
            resolve: Duration::from_millis(80),
            scan: Duration::from_millis(150),
            files: 9000,
            bytes: 40_000_000,
        };
        assert_eq!(parse_workload_reply(&workload_reply(&timings)), Ok(timings));

        let stat = StatReply {
            elapsed: Duration::from_micros(12_345),
            found: 7,
        };
        assert_eq!(parse_stat_reply(&stat_reply(&stat)), Ok(stat));

        let watch = WatchReply {
            mask: IN_ATTRIB,
            name: "a file.js".into(),
        };
        assert_eq!(parse_watch_reply(&watch_reply(&watch)), Ok(watch));
        assert_eq!(
            parse_watch_reply("ok 4"),
            Ok(WatchReply {
                mask: 4,
                name: String::new()
            })
        );
    }

    #[test]
    fn errors_come_back_as_errors() {
        let line = error_reply("no such\nfile");
        assert_eq!(line, "error no such file");
        assert_eq!(parse_read_reply(&line), Err("no such file".into()));
        assert!(parse_read_reply("ok 1 2").is_err());
        assert!(parse_workload_reply("hello").is_err());
    }

    #[test]
    fn fnv1a_matches_the_reference() {
        // Reference values of 64-bit FNV-1a.
        assert_eq!(fnv1a(FNV_OFFSET, b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(FNV_OFFSET, b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(
            fnv1a(fnv1a(FNV_OFFSET, b"foo"), b"bar"),
            fnv1a(FNV_OFFSET, b"foobar")
        );
    }
}
