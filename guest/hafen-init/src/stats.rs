//! Container statistics for `docker stats` (`ReadStats`): the guest's CPU time from `/proc/stat`
//! and the network counters of each container's namespace from `/proc/<pid>/net/dev`.
//!
//! Parsing is pure and tested on the host; [`read`] only opens the files. containerd reports the
//! containers' cgroup statistics itself (`tasks.Metrics`); this covers what Moby reads besides.

use std::io;

use hafen_guest_api::v1::{InterfaceStats, ProcessNetwork, ReadStatsRequest, ReadStatsResponse};

/// The most targets one request may name.
pub const MAX_TARGETS: usize = 1024;

/// The most interface names one request may carry in all, which bounds the answer.
pub const MAX_INTERFACES: usize = 4096;

/// The most bytes read from one `/proc` file: `/proc/stat` grows with the CPU count, `net/dev`
/// with the interfaces; both stay far below this.
const MAX_FILE: u64 = 1 << 20;

/// The fields of `/proc/stat`'s `cpu` line Moby adds up: user, nice, system, idle, iowait, irq,
/// softirq.
const CPU_FIELDS: usize = 7;

/// The guest's CPU time and online CPUs, as Moby's `readSystemCPUUsage` reads `/proc/stat`: the
/// first seven fields of the `cpu` line, in clock ticks, and the number of `cpuN` lines. Reading
/// stops at the first line that is not a CPU line.
///
/// # Errors
///
/// A `cpu` line with fewer than seven values, or a value that is not a number.
pub fn parse_proc_stat(text: &str) -> Result<(u64, u32), String> {
    let mut ticks = 0u64;
    let mut cpus = 0u32;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            break;
        };
        match rest.bytes().next() {
            Some(b' ') => {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                if fields.len() < CPU_FIELDS {
                    return Err("invalid number of cpu fields".to_owned());
                }
                ticks = 0;
                for field in &fields[..CPU_FIELDS] {
                    let value: u64 = field
                        .parse()
                        .map_err(|_| format!("unable to convert value {field} to int"))?;
                    ticks = ticks.saturating_add(value);
                }
            }
            Some(b'0'..=b'9') => cpus = cpus.saturating_add(1),
            _ => break,
        }
    }
    Ok((ticks, cpus))
}

/// The interfaces in a `/proc/net/dev` table; lines that do not parse are skipped.
#[must_use]
pub fn parse_net_dev(text: &str) -> Vec<InterfaceStats> {
    text.lines()
        .filter_map(|line| {
            let (name, values) = line.split_once(':')?;
            let name = name.trim();
            if name.is_empty() || name.contains(char::is_whitespace) || name.contains('|') {
                return None;
            }
            let values = values
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            // Receive: bytes packets errs drop fifo frame compressed multicast; transmit: bytes
            // packets errs drop fifo colls carrier compressed.
            if values.len() < 16 {
                return None;
            }
            Some(InterfaceStats {
                name: name.to_owned(),
                rx_bytes: values[0],
                rx_packets: values[1],
                rx_errors: values[2],
                rx_dropped: values[3],
                tx_bytes: values[8],
                tx_packets: values[9],
                tx_errors: values[10],
                tx_dropped: values[11],
            })
        })
        .collect()
}

/// Checks a request.
///
/// # Errors
///
/// More than [`MAX_TARGETS`] targets or [`MAX_INTERFACES`] interface names.
pub fn check(request: &ReadStatsRequest) -> Result<(), String> {
    if request.targets.len() > MAX_TARGETS {
        return Err(format!(
            "ReadStats names {} targets, at most {MAX_TARGETS} are allowed",
            request.targets.len()
        ));
    }
    let names: usize = request.targets.iter().map(|t| t.interfaces.len()).sum();
    if names > MAX_INTERFACES {
        return Err(format!(
            "ReadStats names {names} interfaces, at most {MAX_INTERFACES} are allowed"
        ));
    }
    Ok(())
}

/// Answers a checked request, reading files with `read_file` (`None`: the file does not exist).
///
/// # Errors
///
/// `/proc/stat` cannot be read or parsed; a process whose `net/dev` cannot be read for another
/// reason than its absence.
pub fn answer(
    request: &ReadStatsRequest,
    mut read_file: impl FnMut(&str) -> io::Result<Option<String>>,
) -> Result<ReadStatsResponse, String> {
    let stat = read_file("/proc/stat")
        .map_err(|error| format!("cannot read /proc/stat: {error}"))?
        .ok_or_else(|| "/proc/stat is missing".to_owned())?;
    let (cpu_ticks, online_cpus) =
        parse_proc_stat(&stat).map_err(|error| format!("error scanning /proc/stat: {error}"))?;
    let mut processes = Vec::with_capacity(request.targets.len());
    for target in &request.targets {
        let pid = target.pid;
        // PID 0 has no `/proc` entry; never read `/proc/self` or the like for it.
        let text = if pid == 0 || target.interfaces.is_empty() {
            None
        } else {
            let path = format!("/proc/{pid}/net/dev");
            read_file(&path).map_err(|error| format!("cannot read {path}: {error}"))?
        };
        let interfaces = text
            .as_deref()
            .map_or_else(Vec::new, parse_net_dev)
            .into_iter()
            .filter(|interface| target.interfaces.contains(&interface.name))
            .collect();
        processes.push(ProcessNetwork {
            pid,
            found: text.is_some(),
            interfaces,
        });
    }
    Ok(ReadStatsResponse {
        cpu_ticks,
        online_cpus,
        processes,
    })
}

/// Reads a `/proc` file, at most [`MAX_FILE`] bytes; `None` if it does not exist (the process
/// is gone: `ENOENT`, or `ESRCH` while it exits).
///
/// # Errors
///
/// Any other failure to read it.
pub fn read_proc_file(path: &str) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    match file.take(MAX_FILE).read_to_string(&mut text) {
        Ok(_) => Ok(Some(text)),
        Err(error) if gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(3) // ESRCH
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::StatsTarget;

    use super::*;

    const PROC_STAT: &str = "\
cpu  2255 34 2290 22625563 6290 127 456 0 0 0
cpu0 1132 34 1441 11311718 3675 127 438 0 0 0
cpu1 1123 0 849 11313845 2614 0 18 0 0 0
intr 114930548 113199788 3 0 5 263 0 4 [... lots more numbers ...]
cpu9 this line is not read
";

    const NET_DEV: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:     140       2    0    0    0     0          0         0      140       2    0    0    0     0       0          0
  eth0: 1296      16    1    2    0     0          0         0      656       8    3    4    0     0       0          0
";

    #[test]
    fn sums_the_first_seven_cpu_fields_and_counts_cpus() {
        let (ticks, cpus) = parse_proc_stat(PROC_STAT).expect("parse");
        assert_eq!(ticks, 2255 + 34 + 2290 + 22_625_563 + 6290 + 127 + 456);
        assert_eq!(cpus, 2);
    }

    #[test]
    fn rejects_short_or_invalid_cpu_lines() {
        assert!(parse_proc_stat("cpu  1 2 3\n").is_err());
        assert!(parse_proc_stat("cpu  1 2 3 4 5 6 x\n").is_err());
        assert_eq!(parse_proc_stat("").expect("empty"), (0, 0));
    }

    #[test]
    fn parses_every_interface() {
        let interfaces = parse_net_dev(NET_DEV);
        assert_eq!(interfaces.len(), 2);
        assert_eq!(interfaces[0].name, "lo");
        assert_eq!(
            interfaces[1],
            InterfaceStats {
                name: "eth0".to_owned(),
                rx_bytes: 1296,
                rx_packets: 16,
                rx_errors: 1,
                rx_dropped: 2,
                tx_bytes: 656,
                tx_packets: 8,
                tx_errors: 3,
                tx_dropped: 4,
            }
        );
        assert_eq!(parse_net_dev("eth0: 1 2 3\n"), Vec::<InterfaceStats>::new());
    }

    fn target(pid: u32, interfaces: &[&str]) -> StatsTarget {
        StatsTarget {
            pid,
            interfaces: interfaces.iter().map(|&name| name.to_owned()).collect(),
        }
    }

    #[test]
    fn answers_per_target_in_order_with_the_named_interfaces() {
        let request = ReadStatsRequest {
            targets: vec![
                target(42, &["eth0", "eth1"]),
                target(7, &["eth0"]),
                target(0, &["eth0"]),
            ],
        };
        let mut read = Vec::new();
        let response = answer(&request, |path| {
            read.push(path.to_owned());
            Ok(match path {
                "/proc/stat" => Some(PROC_STAT.to_owned()),
                "/proc/42/net/dev" => Some(NET_DEV.to_owned()),
                _ => None,
            })
        })
        .expect("answer");
        assert_eq!(read, ["/proc/stat", "/proc/42/net/dev", "/proc/7/net/dev"]);
        assert_eq!(response.online_cpus, 2);
        let summary: Vec<_> = response
            .processes
            .iter()
            .map(|p| {
                let names: Vec<&str> = p.interfaces.iter().map(|i| i.name.as_str()).collect();
                (p.pid, p.found, names)
            })
            .collect();
        assert_eq!(
            summary,
            [
                (42, true, vec!["eth0"]),
                (7, false, vec![]),
                (0, false, vec![])
            ]
        );
    }

    #[test]
    fn does_not_read_a_namespace_without_interfaces() {
        let request = ReadStatsRequest {
            targets: vec![target(9, &[])],
        };
        let response = answer(&request, |path| {
            assert_eq!(path, "/proc/stat");
            Ok(Some(PROC_STAT.to_owned()))
        })
        .expect("answer");
        assert_eq!(
            response.processes[0].interfaces,
            Vec::<InterfaceStats>::new()
        );
    }

    #[test]
    fn fails_without_proc_stat_and_on_read_errors() {
        let request = ReadStatsRequest {
            targets: vec![target(1, &["eth0"])],
        };
        assert!(answer(&request, |_| Ok(None)).is_err());
        let error = answer(&request, |path| {
            if path == "/proc/stat" {
                Ok(Some(PROC_STAT.to_owned()))
            } else {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
        })
        .expect_err("unreadable");
        assert!(error.contains("/proc/1/net/dev"), "{error}");
    }

    #[test]
    fn limits_targets_and_interface_names() {
        let ok = |targets: Vec<StatsTarget>| check(&ReadStatsRequest { targets }).is_ok();
        assert!(ok(vec![target(1, &[]); MAX_TARGETS]));
        assert!(!ok(vec![target(1, &[]); MAX_TARGETS + 1]));
        let names: Vec<&str> = vec!["eth0"; MAX_INTERFACES / 4];
        assert!(ok(vec![target(1, &names); 4]));
        assert!(!ok(vec![target(1, &names); 5]));
    }
}
