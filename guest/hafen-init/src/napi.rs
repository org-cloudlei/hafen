//! Threaded NAPI for the guest's uplink: an experimental, opt-in switch (#79).
//!
//! By default the kernel runs the uplink's receive processing (virtio-net's NAPI poll: TCP/IP,
//! GRO) as softirq on the vCPU that takes the device's interrupt. The scheduler does not see that
//! time, so a receiving process can land on the same vCPU, and a single-stream upload then runs
//! at about half the rate it reaches on the other vCPU (`bench/network.md`). With threaded NAPI
//! (`/sys/class/net/<uplink>/threaded` = 1) the poll runs in kernel threads (`napi/<uplink>-<id>`)
//! that the scheduler places like any task. Whether that helps on Virtualization.framework is
//! open: this module only makes it a measurable switch.
//!
//! The switch is the boot option `hafen.uplink_napi=threaded` ([`crate::boot`]); `hafend` sets
//! it with `--experimental-threaded-napi`. Without it nothing here runs. With it, `hafen-init`
//! writes `1` to the uplink's `threaded` file once, after bringing the interface up, reads the
//! value back and logs the outcome; nothing polls or wakes up afterwards. Only `0` → `1` is
//! done: any other value found there (such as `2`, busy-polling threads in newer kernels, which
//! would spin a vCPU) is left alone, and a write that does not read back as `1` is undone with
//! `0`, the kernel's default. Failures are logged and never stop the network.
//!
//! The pure decision ([`enable_with`]) takes the read and write as closures, so it is tested
//! without a kernel; [`enable_threaded`] and [`napi_threads`] work on a `/sys` and `/proc` root
//! given by the caller (`tests/napi.rs` runs them against a real kernel in a user namespace).

use std::fs;
use std::io;
use std::path::Path;

/// The boot option that turns the switch on (`hafen.uplink_napi=threaded`).
pub const BOOT_OPTION: &str = "hafen.uplink_napi";

/// The longest interface name the kernel accepts (`IFNAMSIZ` − 1).
const MAX_INTERFACE_NAME: usize = 15;

/// The longest task name the kernel keeps (`TASK_COMM_LEN` − 1); longer names are cut.
const MAX_COMM: usize = 15;

/// How the uplink's receive processing runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UplinkNapi {
    /// The kernel's default: softirq on the vCPU that takes the interrupt. Nothing is written.
    #[default]
    Kernel,
    /// Threaded NAPI on the uplink (`hafen.uplink_napi=threaded`).
    Threaded,
}

impl UplinkNapi {
    /// Parses the value of [`BOOT_OPTION`]; only `threaded` is known.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        (value == "threaded").then_some(Self::Threaded)
    }
}

/// The switch took effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enabled {
    /// `0` → `1`, read back as `1`.
    Now,
    /// It already read `1`; nothing was written.
    Already,
}

/// Why the uplink keeps the kernel's default.
#[derive(Debug, thiserror::Error)]
pub enum NapiError {
    /// Not a single path component of at most 15 bytes.
    #[error("{0:?} is not an interface name")]
    InvalidName(String),
    /// The `threaded` file cannot be read: a kernel without the switch (before 5.12) or a
    /// missing interface.
    #[error("cannot read {interface}'s threaded NAPI setting: {source}")]
    Unsupported {
        /// The interface.
        interface: String,
        /// The read error.
        source: io::Error,
    },
    /// The file holds something other than `0` or `1`; left unchanged.
    #[error("{interface}'s threaded NAPI setting is {value:?}, not 0 or 1; left unchanged")]
    Unexpected {
        /// The interface.
        interface: String,
        /// What the file held.
        value: String,
    },
    /// The kernel refused the write, for example because the driver has no NAPI instance.
    #[error("cannot enable threaded NAPI on {interface}: {source}")]
    Refused {
        /// The interface.
        interface: String,
        /// The write error.
        source: io::Error,
    },
    /// The write went through but the value did not read back as `1`; `0` was written again.
    #[error("threaded NAPI on {interface} read back as {value:?} after enabling; reset to 0")]
    NotEffective {
        /// The interface.
        interface: String,
        /// What the file held after the write (or the read error).
        value: String,
    },
}

/// Enables threaded NAPI on `interface` through `<sys>/class/net/<interface>/threaded`
/// (`sys` is `/sys` in the guest), with the rules of [`enable_with`].
///
/// # Errors
///
/// See [`NapiError`]; the setting is then what it was before (or `0`).
pub fn enable_threaded(sys: &Path, interface: &str) -> Result<Enabled, NapiError> {
    if !is_interface_name(interface) {
        return Err(NapiError::InvalidName(interface.to_owned()));
    }
    let file = sys.join("class/net").join(interface).join("threaded");
    enable_with(
        interface,
        || fs::read_to_string(&file),
        |value| fs::write(&file, value),
    )
}

/// The decision behind [`enable_threaded`]: `read` returns the file's content, `write` stores a
/// value. Reads; writes `1` only over `0`; reads back; writes `0` if that is not `1`.
///
/// # Errors
///
/// See [`NapiError`].
pub fn enable_with(
    interface: &str,
    mut read: impl FnMut() -> io::Result<String>,
    mut write: impl FnMut(&str) -> io::Result<()>,
) -> Result<Enabled, NapiError> {
    let before = read().map_err(|source| NapiError::Unsupported {
        interface: interface.to_owned(),
        source,
    })?;
    match before.trim() {
        "1" => return Ok(Enabled::Already),
        "0" => {}
        other => {
            return Err(NapiError::Unexpected {
                interface: interface.to_owned(),
                value: other.to_owned(),
            });
        }
    }
    write("1").map_err(|source| NapiError::Refused {
        interface: interface.to_owned(),
        source,
    })?;
    let after = read().map_or_else(|error| error.to_string(), |value| value.trim().to_owned());
    if after == "1" {
        return Ok(Enabled::Now);
    }
    // Back to the kernel's default; if even that fails there is nothing more to do here.
    let _reset = write("0");
    Err(NapiError::NotEffective {
        interface: interface.to_owned(),
        value: after,
    })
}

/// The process IDs of `interface`'s NAPI kernel threads (`napi/<interface>-<napi id>`), from
/// `<proc>/<pid>/comm`, sorted. Empty without threaded NAPI. Processes that end while the
/// directory is read are skipped.
///
/// # Errors
///
/// If `proc` cannot be listed.
pub fn napi_threads(proc: &Path, interface: &str) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for entry in fs::read_dir(proc)? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(comm) = fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if is_napi_thread(comm.trim_end_matches('\n'), interface) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    Ok(pids)
}

/// Whether a task named `comm` is a NAPI thread of `interface`. The kernel names them
/// `napi/<interface>-<napi id>` and cuts the name to 15 bytes.
#[must_use]
pub fn is_napi_thread(comm: &str, interface: &str) -> bool {
    let prefix = format!("napi/{interface}-");
    if prefix.len() < MAX_COMM {
        comm.starts_with(&prefix) && comm.len() > prefix.len()
    } else {
        comm.len() == MAX_COMM && prefix.as_bytes().starts_with(comm.as_bytes())
    }
}

/// One path component of 1 to 15 bytes without `/`, whitespace or NUL, not `.` or `..`.
fn is_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_INTERFACE_NAME
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c == '/' || c == ':' || c == '\0' || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A `threaded` file: what reads return, and every write.
    struct Knob {
        reads: RefCell<Vec<io::Result<String>>>,
        writes: RefCell<Vec<String>>,
    }

    impl Knob {
        fn new(reads: Vec<io::Result<String>>) -> Self {
            Self {
                reads: RefCell::new(reads.into_iter().rev().collect()),
                writes: RefCell::new(Vec::new()),
            }
        }

        fn enable(&self, write: impl Fn(&str) -> io::Result<()>) -> Result<Enabled, NapiError> {
            enable_with(
                "eth0",
                || self.reads.borrow_mut().pop().expect("an expected read"),
                |value| {
                    self.writes.borrow_mut().push(value.to_owned());
                    write(value)
                },
            )
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a successful read, next to the failed ones"
    )]
    fn ok(value: &str) -> io::Result<String> {
        Ok(value.to_owned())
    }

    #[test]
    fn only_threaded_is_a_known_value() {
        assert_eq!(UplinkNapi::parse("threaded"), Some(UplinkNapi::Threaded));
        for other in ["", "1", "on", "Threaded", "busy-poll", "2"] {
            assert_eq!(UplinkNapi::parse(other), None, "{other}");
        }
        assert_eq!(UplinkNapi::default(), UplinkNapi::Kernel);
    }

    #[test]
    fn enables_and_checks_the_value() {
        let knob = Knob::new(vec![ok("0\n"), ok("1\n")]);
        assert_eq!(knob.enable(|_| Ok(())).expect("enabled"), Enabled::Now);
        assert_eq!(*knob.writes.borrow(), ["1"]);
    }

    #[test]
    fn leaves_an_enabled_switch_alone() {
        let knob = Knob::new(vec![ok("1\n")]);
        assert_eq!(knob.enable(|_| Ok(())).expect("enabled"), Enabled::Already);
        assert!(knob.writes.borrow().is_empty());
    }

    #[test]
    fn never_touches_other_values() {
        // 2: busy-polling NAPI threads (newer kernels), which would keep a vCPU spinning.
        for value in ["2\n", "", "garbage"] {
            let knob = Knob::new(vec![ok(value)]);
            let error = knob.enable(|_| Ok(())).expect_err(value);
            assert!(matches!(error, NapiError::Unexpected { .. }), "{error}");
            assert!(knob.writes.borrow().is_empty(), "{value}");
        }
    }

    #[test]
    fn a_missing_switch_is_unsupported() {
        let knob = Knob::new(vec![Err(io::ErrorKind::NotFound.into())]);
        let error = knob.enable(|_| Ok(())).expect_err("no file");
        assert!(matches!(error, NapiError::Unsupported { .. }), "{error}");
        assert!(knob.writes.borrow().is_empty());
    }

    #[test]
    fn a_refused_write_changes_nothing() {
        // The kernel's answer for a device without NAPI instances.
        let knob = Knob::new(vec![ok("0\n")]);
        let error = knob
            .enable(|_| Err(io::Error::from_raw_os_error(95)))
            .expect_err("refused");
        assert!(matches!(error, NapiError::Refused { .. }), "{error}");
        assert_eq!(*knob.writes.borrow(), ["1"]);
    }

    #[test]
    fn a_value_that_does_not_stick_is_reset() {
        for after in [ok("0\n"), ok("2\n"), Err(io::ErrorKind::NotFound.into())] {
            let knob = Knob::new(vec![ok("0\n"), after]);
            let error = knob.enable(|_| Ok(())).expect_err("not effective");
            assert!(matches!(error, NapiError::NotEffective { .. }), "{error}");
            assert_eq!(*knob.writes.borrow(), ["1", "0"]);
        }
    }

    #[test]
    fn works_on_a_sysfs_tree() {
        let sys = scratch("sysfs");
        let dir = sys.join("class/net/eth0");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("threaded"), "0\n").expect("file");
        assert_eq!(
            enable_threaded(&sys, "eth0").expect("enabled"),
            Enabled::Now
        );
        assert_eq!(fs::read_to_string(dir.join("threaded")).expect("read"), "1");
        let missing = enable_threaded(&sys, "eth1").expect_err("no such interface");
        assert!(
            matches!(missing, NapiError::Unsupported { .. }),
            "{missing}"
        );
        fs::remove_dir_all(&sys).expect("cleanup");
    }

    #[test]
    fn rejects_names_that_are_not_one_interface() {
        let sys = Path::new("/nonexistent");
        for name in [
            "",
            ".",
            "..",
            "../eth0",
            "eth0/..",
            "a b",
            "sixteen-bytes-xx",
        ] {
            let error = enable_threaded(sys, name).expect_err(name);
            assert!(
                matches!(error, NapiError::InvalidName(_)),
                "{name}: {error}"
            );
        }
        assert!(is_interface_name("fifteen-bytes-x"));
    }

    #[test]
    fn recognizes_napi_threads_by_name() {
        assert!(is_napi_thread("napi/eth0-8193", "eth0"));
        assert!(!is_napi_thread("napi/eth0-", "eth0"));
        assert!(!is_napi_thread("napi/eth01-8193", "eth0"));
        assert!(!is_napi_thread("ksoftirqd/0", "eth0"));
        // Cut to 15 bytes: "napi/" + a 10-byte name.
        assert!(is_napi_thread("napi/abcdefghij", "abcdefghij"));
        assert!(is_napi_thread("napi/abcdefghij", "abcdefghijk"));
        assert!(!is_napi_thread("napi/abcdefghi", "abcdefghijk"));
    }

    #[test]
    fn lists_napi_threads_from_proc() {
        let proc = scratch("proc");
        for (pid, comm) in [
            ("1", "hafen-init\n"),
            ("40", "napi/eth0-8194\n"),
            ("12", "napi/eth0-8193\n"),
            ("13", "napi/veth1-8195\n"),
        ] {
            fs::create_dir_all(proc.join(pid)).expect("dir");
            fs::write(proc.join(pid).join("comm"), comm).expect("comm");
        }
        fs::create_dir_all(proc.join("self")).expect("dir");
        fs::create_dir_all(proc.join("99")).expect("a process without comm");
        assert_eq!(napi_threads(&proc, "eth0").expect("list"), [12, 40]);
        assert_eq!(
            napi_threads(&proc, "eth1").expect("list"),
            Vec::<u32>::new()
        );
        fs::remove_dir_all(&proc).expect("cleanup");
    }

    /// A fresh directory for one test.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hafen-init-napi-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }
}
