//! Boot options for `hafen-init` from the kernel command line (pure parsing).
//!
//! The options use a `hafen.` prefix. The kernel treats dotted parameters as module parameters
//! and passes them neither to PID 1's argv nor to its environment, so `hafen-init` reads them
//! from `/proc/cmdline`. The first two name a block device, which the host attaches:
//!
//! | Option | Effect |
//! |---|---|
//! | `hafen.data=/dev/vdb` | ext4 data disk for `/var/lib` (containerd's images and snapshots); without it `/var/lib` is a tmpfs |
//! | `hafen.selftest=/dev/vdc` | test disk (erofs, `cargo xtask rootfs`): `hafen-init` runs its `/run` once containerd is up and powers off when it ends |
//! | `hafen.uplink_napi=threaded` | experimental: the uplink's receive processing in kernel threads ([`crate::napi`], #79); without it the kernel's default |

use crate::napi::{BOOT_OPTION, UplinkNapi};

/// Options read from the kernel command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootOptions {
    /// Block device with the ext4 data file system for `/var/lib` (`hafen.data`).
    pub data_disk: Option<String>,
    /// Block device with the self-test (`hafen.selftest`).
    pub selftest_disk: Option<String>,
    /// How the uplink's receive processing runs (`hafen.uplink_napi`).
    pub uplink_napi: UplinkNapi,
}

/// An option was given with a value it does not accept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("ignoring {name}={value:?}: expected {expected}")]
pub struct InvalidOption {
    /// Parameter name.
    pub name: String,
    /// Rejected value.
    pub value: String,
    /// What the option accepts.
    pub expected: &'static str,
}

impl BootOptions {
    /// Parses the content of `/proc/cmdline`. Unknown parameters are skipped; invalid values of
    /// known ones are skipped and returned as warnings, so a bad command line never stops the
    /// boot. A later occurrence of an option overrides an earlier one, as in the kernel.
    #[must_use]
    pub fn parse(cmdline: &str) -> (Self, Vec<InvalidOption>) {
        let mut options = Self::default();
        let mut invalid = Vec::new();
        for (name, value) in params(cmdline) {
            if name == BOOT_OPTION {
                match value.and_then(UplinkNapi::parse) {
                    Some(mode) => options.uplink_napi = mode,
                    None => invalid.push(InvalidOption {
                        name: name.to_owned(),
                        value: value.unwrap_or_default().to_owned(),
                        expected: "threaded",
                    }),
                }
                continue;
            }
            let slot = match name {
                "hafen.data" => &mut options.data_disk,
                "hafen.selftest" => &mut options.selftest_disk,
                _ => continue,
            };
            match value {
                Some(value) if is_device_path(value) => *slot = Some(value.to_owned()),
                _ => invalid.push(InvalidOption {
                    name: name.to_owned(),
                    value: value.unwrap_or_default().to_owned(),
                    expected: "a device path under /dev/",
                }),
            }
        }
        (options, invalid)
    }
}

/// `/dev/<name>` without `..` or empty components.
fn is_device_path(path: &str) -> bool {
    path.strip_prefix("/dev/").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('/')
                .all(|c| !c.is_empty() && c != "." && c != "..")
    })
}

/// Splits a command line into `(name, value)` pairs like the kernel's `next_arg`: parameters are
/// separated by whitespace, double quotes protect whitespace and are removed.
fn params(cmdline: &str) -> Vec<(&str, Option<&str>)> {
    let mut params = Vec::new();
    let mut rest = cmdline.trim_start();
    while !rest.is_empty() {
        let mut in_quotes = false;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                if c == '"' {
                    in_quotes = !in_quotes;
                }
                c.is_whitespace() && !in_quotes
            })
            .map_or(rest.len(), |(i, _)| i);
        let param = &rest[..end];
        rest = rest[end..].trim_start();
        let (name, value) = match param.split_once('=') {
            Some((name, value)) => (name, Some(unquote(value))),
            None => (param, None),
        };
        params.push((unquote(name), value));
    }
    params
}

fn unquote(s: &str) -> &str {
    let s = s.strip_prefix('"').unwrap_or(s);
    s.strip_suffix('"').unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_cmdline_has_no_options() {
        let (options, invalid) = BootOptions::parse(
            "panic=-1 rcupdate.rcu_expedited=1 root=/dev/vda rootfstype=erofs ro console=hvc0\n",
        );
        assert_eq!(options, BootOptions::default());
        assert_eq!(invalid, []);
    }

    #[test]
    fn reads_data_and_selftest_disks() {
        let (options, invalid) = BootOptions::parse(
            "root=/dev/vda ro hafen.data=/dev/vdb HAFEN_LOG=debug hafen.selftest=\"/dev/vdc\"",
        );
        assert_eq!(options.data_disk.as_deref(), Some("/dev/vdb"));
        assert_eq!(options.selftest_disk.as_deref(), Some("/dev/vdc"));
        assert_eq!(invalid, []);
    }

    #[test]
    fn later_options_win() {
        let (options, _) = BootOptions::parse("hafen.data=/dev/vdb hafen.data=/dev/vdc");
        assert_eq!(options.data_disk.as_deref(), Some("/dev/vdc"));
    }

    #[test]
    fn rejects_values_that_are_not_device_paths() {
        let (options, invalid) = BootOptions::parse(
            "hafen.data hafen.data=/etc/passwd hafen.selftest=/dev/../etc hafen.data=/dev/",
        );
        assert_eq!(options, BootOptions::default());
        let values: Vec<_> = invalid.iter().map(|i| i.value.as_str()).collect();
        assert_eq!(values, ["", "/etc/passwd", "/dev/../etc", "/dev/"]);
    }

    #[test]
    fn threaded_napi_is_opt_in() {
        let (options, invalid) = BootOptions::parse("root=/dev/vda hafen.uplink_napi=threaded");
        assert_eq!(options.uplink_napi, UplinkNapi::Threaded);
        assert_eq!(invalid, []);

        // Unknown values keep the kernel's default and are reported; the last valid one wins.
        let (options, invalid) =
            BootOptions::parse("hafen.uplink_napi hafen.uplink_napi=1 hafen.uplink_napi=busy");
        assert_eq!(options.uplink_napi, UplinkNapi::Kernel);
        let values: Vec<_> = invalid.iter().map(|i| i.value.as_str()).collect();
        assert_eq!(values, ["", "1", "busy"]);
        assert_eq!(
            invalid[2].to_string(),
            "ignoring hafen.uplink_napi=\"busy\": expected threaded"
        );
    }

    #[test]
    fn quoted_values_keep_their_spaces() {
        assert_eq!(
            params("a=\"x y\" b c=1"),
            [("a", Some("x y")), ("b", None), ("c", Some("1"))]
        );
        assert_eq!(params("   \n"), []);
    }

    #[test]
    fn device_paths() {
        assert!(is_device_path("/dev/vdb"));
        assert!(is_device_path("/dev/disk/by-label/data"));
        for path in [
            "/dev/",
            "/dev//vdb",
            "/dev/./vdb",
            "dev/vdb",
            "/devices/x",
            "",
        ] {
            assert!(!is_device_path(path), "{path}");
        }
    }
}
