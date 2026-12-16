//! What `/proc` says about a container's processes (`ListProcesses`, for `docker top`).
//!
//! The host names the PIDs (containerd's `tasks.ListPids` of one container); only those are read,
//! so no other guest process is ever reported, and nothing is executed. [`plan`] checks the
//! request, [`list`] reads `/proc/<pid>/{stat,status,cmdline}` below a given root (`/proc` in the
//! guest, a directory of fixtures in tests). The parsers are pure and treat the files' contents
//! as untrusted: a container chooses its processes' names and arguments.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use hafen_guest_api::v1::{GuestProcess, ListProcessesRequest, ListProcessesResponse};
use hafen_guest_api::{MAX_LIST_PROCESSES, MAX_PROCESS_ARGS_LEN};

use crate::control::parse_proc_uptime;

/// Clock ticks per second of the times in `/proc/<pid>/stat` (`USER_HZ`, part of Linux's ABI
/// and 100 on arm64).
const USER_HZ: u64 = 100;

/// Largest `stat` or `status` file read (a few hundred bytes and about 1.5 KiB in practice).
const MAX_PROC_FILE_LEN: u64 = 16 << 10;

/// Checks a request: at most [`MAX_LIST_PROCESSES`] PIDs, none of them 0. Duplicates are
/// dropped, the order is kept. The error text is for the host.
pub fn plan(request: &ListProcessesRequest) -> Result<Vec<u32>, String> {
    if request.pids.len() > MAX_LIST_PROCESSES {
        return Err(format!(
            "{} PIDs requested, at most {MAX_LIST_PROCESSES} per request",
            request.pids.len()
        ));
    }
    if request.pids.contains(&0) {
        return Err("PID 0 is not a process".to_owned());
    }
    let mut seen = HashSet::new();
    Ok(request
        .pids
        .iter()
        .copied()
        .filter(|pid| seen.insert(*pid))
        .collect())
}

/// Reads the processes `pids` below `proc_root` (`/proc`). A PID whose files cannot be read or
/// make no sense (it exited meanwhile) is left out.
#[must_use]
pub fn list(proc_root: &Path, pids: &[u32]) -> ListProcessesResponse {
    let read_small = |name: &str| read_bounded(&proc_root.join(name), MAX_PROC_FILE_LEN);
    let uptime_ms = read_small("uptime")
        .ok()
        .and_then(|text| parse_proc_uptime(&String::from_utf8_lossy(&text)))
        .map_or(0, |uptime| {
            u64::try_from(uptime.as_millis()).unwrap_or(u64::MAX)
        });
    let memory_total_bytes = read_small("meminfo")
        .ok()
        .and_then(|text| kib_field(&String::from_utf8_lossy(&text), "MemTotal:"))
        .unwrap_or_default();
    let processes = pids
        .iter()
        .filter_map(|pid| read_process(&proc_root.join(pid.to_string()), *pid))
        .collect();
    ListProcessesResponse {
        processes,
        uptime_ms,
        memory_total_bytes,
    }
}

fn read_process(dir: &Path, pid: u32) -> Option<GuestProcess> {
    let stat = read_bounded(&dir.join("stat"), MAX_PROC_FILE_LEN).ok()?;
    let mut process = parse_stat(&String::from_utf8_lossy(&stat)).filter(|p| p.pid == pid)?;
    // `status` and `cmdline` may vanish if the process exits now; it is still reported.
    if let Ok(status) = read_bounded(&dir.join("status"), MAX_PROC_FILE_LEN) {
        apply_status(&mut process, &String::from_utf8_lossy(&status));
    }
    let limit = u64::try_from(MAX_PROCESS_ARGS_LEN).unwrap_or(u64::MAX) + 1;
    if let Ok(cmdline) = read_bounded(&dir.join("cmdline"), limit) {
        (process.args, process.args_truncated) = parse_cmdline(&cmdline);
    }
    Some(process)
}

/// At most `limit` bytes of `path`.
fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    File::open(path)?.take(limit).read_to_end(&mut content)?;
    Ok(content)
}

/// Parses `/proc/<pid>/stat`. The name (`comm`) is whatever lies between the first `(` and the
/// last `)`, since it may contain spaces and parentheses itself.
#[must_use]
pub fn parse_stat(text: &str) -> Option<GuestProcess> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close < open {
        return None;
    }
    let pid = text[..open].trim().parse().ok()?;
    let comm = text[open + 1..close].to_owned();
    // Fields 3 onwards (`man 5 proc`), so index 0 is field 3 (`state`).
    let fields: Vec<&str> = text[close + 1..].split_ascii_whitespace().collect();
    let field = |n: usize| fields.get(n - 3).copied();
    let number = |n: usize| field(n).and_then(|f| f.parse::<i64>().ok());
    let unsigned = |n: usize| number(n).and_then(|v| u32::try_from(v).ok());
    let signed = |n: usize| number(n).and_then(|v| i32::try_from(v).ok());
    let ticks_ms = |n: usize| {
        field(n)
            .and_then(|f| f.parse::<u64>().ok())
            .map(|ticks| ticks.saturating_mul(1000) / USER_HZ)
    };
    let state = field(3)?;
    if state.chars().count() != 1 {
        return None;
    }
    Some(GuestProcess {
        pid,
        ppid: unsigned(4)?,
        pgid: unsigned(5)?,
        sid: unsigned(6)?,
        // `tty_nr` is an int holding a dev_t; keep its bits.
        tty: signed(7)?.cast_unsigned(),
        tpgid: signed(8)?,
        state: state.to_owned(),
        flags: unsigned(9)?,
        user_time_ms: ticks_ms(14)?,
        system_time_ms: ticks_ms(15)?,
        priority: signed(18)?,
        nice: signed(19)?,
        threads: unsigned(20)?,
        start_time_ms: ticks_ms(22)?,
        virtual_bytes: field(23).and_then(|f| f.parse().ok())?,
        // Kernels too old for `processor` leave it out.
        processor: signed(39).unwrap_or(-1),
        comm,
        ..GuestProcess::default()
    })
}

/// Takes the user and group IDs and the resident memory from `/proc/<pid>/status`.
pub fn apply_status(process: &mut GuestProcess, text: &str) {
    for line in text.lines() {
        if let Some(ids) = line.strip_prefix("Uid:") {
            let mut ids = ids.split_ascii_whitespace().map(str::parse::<u32>);
            if let (Some(Ok(real)), Some(Ok(effective))) = (ids.next(), ids.next()) {
                (process.uid, process.euid) = (real, effective);
            }
        } else if let Some(ids) = line.strip_prefix("Gid:") {
            let mut ids = ids.split_ascii_whitespace().map(str::parse::<u32>);
            if let (Some(Ok(real)), Some(Ok(effective))) = (ids.next(), ids.next()) {
                (process.gid, process.egid) = (real, effective);
            }
        }
    }
    process.resident_bytes = kib_field(text, "VmRSS:").unwrap_or_default();
}

/// Splits a command line at its NUL bytes. Content past [`MAX_PROCESS_ARGS_LEN`] bytes is cut
/// (and reported as truncated); invalid UTF-8 is replaced.
#[must_use]
pub fn parse_cmdline(raw: &[u8]) -> (Vec<String>, bool) {
    let truncated = raw.len() > MAX_PROCESS_ARGS_LEN;
    let raw = &raw[..raw.len().min(MAX_PROCESS_ARGS_LEN)];
    // A process may overwrite its arguments with one string (no NULs, or a trailing NUL).
    let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
    if raw.is_empty() {
        return (Vec::new(), truncated);
    }
    let args = raw
        .split(|byte| *byte == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    (args, truncated)
}

/// A `Name:   123 kB` line of `/proc/meminfo` or `/proc/<pid>/status`, in bytes.
fn kib_field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(name))?;
    let kib: u64 = line.split_ascii_whitespace().next()?.parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const STAT: &str = "42 (my (odd) name) S 1 42 42 34816 42 4194560 120 0 0 0 250 50 0 0 20 0 \
                        3 0 1234 4321280 180 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 2 0 \
                        0 0 0 0\n";

    const STATUS: &str = "Name:\tsh\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1001\t1000\t\
                          1000\nGid:\t50\t51\t50\t50\nVmSize:\t    4220 kB\nVmRSS:\t     720 kB\n";

    #[test]
    fn plan_bounds_and_deduplicates() {
        let request = |pids: Vec<u32>| ListProcessesRequest { pids };
        assert_eq!(plan(&request(vec![5, 3, 5, 9])), Ok(vec![5, 3, 9]));
        assert_eq!(plan(&request(Vec::new())), Ok(Vec::new()));
        assert!(plan(&request(vec![1, 0])).is_err());
        let too_many: Vec<u32> = (1..=u32::try_from(MAX_LIST_PROCESSES + 1).unwrap()).collect();
        assert!(plan(&request(too_many)).unwrap_err().contains("at most"));
    }

    #[test]
    fn parses_stat_with_a_hostile_name() {
        let process = parse_stat(STAT).expect("parsed");
        assert_eq!(process.pid, 42);
        assert_eq!(process.comm, "my (odd) name");
        assert_eq!(process.state, "S");
        assert_eq!((process.ppid, process.pgid, process.sid), (1, 42, 42));
        assert_eq!((process.tty, process.tpgid), (34816, 42));
        assert_eq!((process.user_time_ms, process.system_time_ms), (2500, 500));
        assert_eq!(
            (process.priority, process.nice, process.threads),
            (20, 0, 3)
        );
        assert_eq!(process.start_time_ms, 12340);
        assert_eq!(process.virtual_bytes, 4_321_280);
        assert_eq!(process.processor, 2);
    }

    #[test]
    fn rejects_malformed_stat() {
        for text in [
            "",
            "42 sh S 1",
            "42 )sh( S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 1 1",
            "42 (sh) S 1",
            "x (sh) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 1 1",
            "42 (sh) SS 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 1 1",
        ] {
            assert_eq!(parse_stat(text), None, "{text:?}");
        }
        // Without `processor` (old kernels) the CPU is unknown.
        let short = "7 (sh) R 1 7 7 0 -1 0 0 0 0 0 1 2 0 0 20 0 1 0 3 4096 1";
        assert_eq!(parse_stat(short).expect("parsed").processor, -1);
    }

    #[test]
    fn applies_status() {
        let mut process = GuestProcess::default();
        apply_status(&mut process, STATUS);
        assert_eq!((process.uid, process.euid), (1000, 1001));
        assert_eq!((process.gid, process.egid), (50, 51));
        assert_eq!(process.resident_bytes, 720 * 1024);
        // A zombie has no memory lines.
        let mut zombie = GuestProcess::default();
        apply_status(&mut zombie, "Uid:\t0\t0\t0\t0\n");
        assert_eq!(zombie.resident_bytes, 0);
    }

    #[test]
    fn splits_command_lines() {
        let (args, truncated) = parse_cmdline(b"/bin/sh\0-c\0top &&  true\0");
        assert_eq!(args, ["/bin/sh", "-c", "top &&  true"]);
        assert!(!truncated);
        assert_eq!(parse_cmdline(b""), (Vec::new(), false));
        // Rewritten by the process: one string with spaces, no NUL.
        assert_eq!(
            parse_cmdline(b"nginx: worker process").0,
            ["nginx: worker process"]
        );
        // Empty arguments stay.
        assert_eq!(parse_cmdline(b"a\0\0b\0").0, ["a", "", "b"]);
        assert_eq!(parse_cmdline(b"\xff\0").0, ["\u{fffd}"]);
        let long = vec![b'x'; MAX_PROCESS_ARGS_LEN + 1];
        let (args, truncated) = parse_cmdline(&long);
        assert!(truncated);
        assert_eq!(args[0].len(), MAX_PROCESS_ARGS_LEN);
    }

    #[test]
    fn lists_only_the_requested_processes() {
        let root = std::env::temp_dir().join(format!("hafen-procs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (pid, comm) in [(42, "top"), (43, "sh"), (44, "secret")] {
            let dir = root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let stat = STAT
                .replacen("42 (my (odd) name)", &format!("{pid} ({comm})"), 1)
                .replace(" 42 42 34816 42 ", &format!(" {pid} {pid} 34816 {pid} "));
            fs::write(dir.join("stat"), stat).unwrap();
            fs::write(dir.join("status"), STATUS).unwrap();
            fs::write(dir.join("cmdline"), format!("{comm}\0-d\0")).unwrap();
        }
        // A stat file that names another PID is not trusted.
        fs::create_dir_all(root.join("50")).unwrap();
        fs::write(root.join("50/stat"), STAT).unwrap();
        fs::write(root.join("uptime"), "100.50 300.00\n").unwrap();
        fs::write(root.join("meminfo"), "MemTotal:  2048 kB\nMemFree: 1 kB\n").unwrap();

        let listed = list(&root, &[43, 42, 99, 50]);
        let _ = fs::remove_dir_all(&root);
        let names: Vec<&str> = listed.processes.iter().map(|p| p.comm.as_str()).collect();
        assert_eq!(names, ["sh", "top"]);
        assert_eq!(listed.processes[0].args, ["sh", "-d"]);
        assert_eq!(listed.processes[0].uid, 1000);
        assert_eq!(listed.uptime_ms, 100_500);
        assert_eq!(listed.memory_total_bytes, 2048 * 1024);
    }

    /// The real `/proc` of the machine running the test: this process, as `ps` would see it.
    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_real_proc() {
        let pid = std::process::id();
        let listed = list(Path::new("/proc"), &[pid, u32::MAX]);
        let [me] = listed.processes.as_slice() else {
            panic!("expected only this process: {listed:?}");
        };
        assert_eq!(me.pid, pid);
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        // The main thread waits for the test threads.
        assert!(["R", "S"].contains(&me.state.as_str()), "{}", me.state);
        let exe = std::env::args().next().expect("argv[0]");
        assert_eq!(me.args.first(), Some(&exe));
        assert!(me.threads >= 1);
        assert!(me.resident_bytes > 0 && me.virtual_bytes > me.resident_bytes);
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        let uid_line = status.lines().find(|l| l.starts_with("Uid:")).expect("Uid");
        assert!(uid_line.contains(&me.uid.to_string()), "{uid_line}");
        assert!(listed.uptime_ms >= me.start_time_ms);
        assert!(listed.memory_total_bytes > 0);
    }
}
