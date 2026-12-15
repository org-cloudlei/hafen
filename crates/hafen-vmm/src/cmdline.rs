//! Linux kernel command line, built from validated parameters.

use std::fmt;

/// The guest device of the first virtio block disk, where Hafen's root file system lives.
pub const ROOT_DISK_DEVICE: &str = "/dev/vda";

/// Longest command line the arm64 kernel accepts (`COMMAND_LINE_SIZE`), without the final NUL.
pub const MAX_CMDLINE_LEN: usize = 2047;

/// Errors while building a kernel command line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CmdlineError {
    /// The parameter name is empty or contains whitespace, `=`, `"` or control characters.
    #[error("invalid kernel parameter name {0:?}")]
    InvalidName(String),
    /// The value contains `"` or control characters, which the kernel cannot quote.
    #[error("invalid value {value:?} for kernel parameter `{name}`")]
    InvalidValue {
        /// Parameter name.
        name: String,
        /// Rejected value.
        value: String,
    },
    /// The rendered command line exceeds [`MAX_CMDLINE_LEN`].
    #[error("kernel command line is {len} bytes long, the limit is {MAX_CMDLINE_LEN}")]
    TooLong {
        /// Rendered length.
        len: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Param {
    name: String,
    value: Option<String>,
}

/// A kernel command line: an ordered list of `name` and `name=value` parameters.
///
/// Values containing whitespace are quoted when rendered (`name="a b"`), which is the only quoting
/// the kernel understands. Parameters the kernel does not know (such as `HAFEN_LOG=debug`) end up
/// in the environment of PID 1.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelCmdline {
    params: Vec<Param>,
}

impl KernelCmdline {
    /// Creates an empty command line.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The command line every Hafen guest boots with. Callers append their own parameters.
    ///
    /// - `panic=-1`: a kernel panic reboots at once, which ends the VM (reported as an unexpected
    ///   stop), instead of hanging.
    /// - `rcupdate.rcu_expedited=1`: keep RCU grace periods expedited after boot. Mounting
    ///   cgroup2 in `hafen-init` otherwise waits ≈ 11 ms for a normal grace period. Expedited
    ///   grace periods interrupt only CPUs that are not idle, so an idle guest is not woken.
    ///
    /// Deliberately absent: `driver_async_probe=virtio-pci`. It makes boot faster, but the
    /// kernel opens `/dev/console` for PID 1 before it waits for async probes, so PID 1 can
    /// start without a console (virtio-console not probed yet) and dies. Measurements and the
    /// analysis: `bench/vm.md` (#99).
    #[must_use]
    pub fn guest_defaults() -> Self {
        let params = [("panic", "-1"), ("rcupdate.rcu_expedited", "1")];
        Self {
            params: params
                .into_iter()
                .map(|(name, value)| Param {
                    name: name.to_owned(),
                    value: Some(value.to_owned()),
                })
                .collect(),
        }
    }

    /// Appends `root=/dev/vda rootfstype=erofs ro`: the kernel mounts the read-only erofs image
    /// on the first disk as `/` and runs `/sbin/init` from it (`guest/rootfs/README.md`). Only
    /// for VMs that boot from that disk ([`GuestRoot::Erofs`](crate::GuestRoot::Erofs) adds it);
    /// an initramfs boot must not carry it.
    ///
    /// Deliberately absent: `rootwait`. The kernel waits for synchronous device probes before it
    /// mounts the root, and virtio-blk probes synchronously, so the disk is always there; if it
    /// is missing, a panic (`panic=-1`: the VM stops) is better than waiting forever.
    pub fn push_erofs_root(&mut self) -> &mut Self {
        for (name, value) in [
            ("root", Some(ROOT_DISK_DEVICE)),
            ("rootfstype", Some("erofs")),
            ("ro", None),
        ] {
            self.params.push(Param {
                name: name.to_owned(),
                value: value.map(str::to_owned),
            });
        }
        self
    }

    /// Appends `name=value`.
    pub fn push(&mut self, name: &str, value: &str) -> Result<&mut Self, CmdlineError> {
        check_name(name)?;
        check_value(name, value)?;
        self.params.push(Param {
            name: name.to_owned(),
            value: Some(value.to_owned()),
        });
        Ok(self)
    }

    /// Appends a parameter without a value, such as `quiet`.
    pub fn push_flag(&mut self, name: &str) -> Result<&mut Self, CmdlineError> {
        check_name(name)?;
        self.params.push(Param {
            name: name.to_owned(),
            value: None,
        });
        Ok(self)
    }

    /// Builder-style [`push`](Self::push).
    pub fn with(mut self, name: &str, value: &str) -> Result<Self, CmdlineError> {
        self.push(name, value)?;
        Ok(self)
    }

    /// Builder-style [`push_flag`](Self::push_flag).
    pub fn with_flag(mut self, name: &str) -> Result<Self, CmdlineError> {
        self.push_flag(name)?;
        Ok(self)
    }

    /// `true` if a parameter called `name` is present (with or without a value).
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.params.iter().any(|p| p.name == name)
    }

    /// The value of the last parameter called `name`. `Some(None)` for a flag.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Option<&str>> {
        self.params
            .iter()
            .rev()
            .find(|p| p.name == name)
            .map(|p| p.value.as_deref())
    }

    /// Appends `name=value` unless a parameter called `name` is already present. Backends use
    /// this for defaults the caller may override, such as `console=`.
    pub fn push_default(&mut self, name: &str, value: &str) -> Result<&mut Self, CmdlineError> {
        if !self.contains(name) {
            self.push(name, value)?;
        }
        Ok(self)
    }

    /// `true` if there are no parameters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }

    /// Renders the command line and checks its length.
    pub fn render(&self) -> Result<String, CmdlineError> {
        let rendered = self.to_string();
        if rendered.len() > MAX_CMDLINE_LEN {
            return Err(CmdlineError::TooLong {
                len: rendered.len(),
            });
        }
        Ok(rendered)
    }
}

impl fmt::Display for KernelCmdline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, param) in self.params.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            f.write_str(&param.name)?;
            match &param.value {
                None => {}
                Some(value) if value.is_empty() || value.contains(char::is_whitespace) => {
                    write!(f, "=\"{value}\"")?;
                }
                Some(value) => write!(f, "={value}")?,
            }
        }
        Ok(())
    }
}

fn check_name(name: &str) -> Result<(), CmdlineError> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '=' && c != '"');
    if valid {
        Ok(())
    } else {
        Err(CmdlineError::InvalidName(name.to_owned()))
    }
}

fn check_value(name: &str, value: &str) -> Result<(), CmdlineError> {
    // Tabs and newlines would be whitespace the kernel splits on even inside quotes.
    let valid = value
        .chars()
        .all(|c| c == ' ' || (!c.is_control() && c != '"'));
    if valid {
        Ok(())
    } else {
        Err(CmdlineError::InvalidValue {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_params_in_order() {
        let cmdline = KernelCmdline::new()
            .with("console", "hvc0")
            .and_then(|c| c.with_flag("quiet"))
            .and_then(|c| c.with("HAFEN_LOG", "debug"))
            .expect("valid");
        assert_eq!(cmdline.to_string(), "console=hvc0 quiet HAFEN_LOG=debug");
    }

    #[test]
    fn quotes_values_with_spaces_and_empty_values() {
        let cmdline = KernelCmdline::new()
            .with("dyndbg", "file foo.c +p")
            .and_then(|c| c.with("empty", ""))
            .expect("valid");
        assert_eq!(cmdline.to_string(), r#"dyndbg="file foo.c +p" empty="""#);
    }

    #[test]
    fn empty_cmdline_renders_empty() {
        assert_eq!(KernelCmdline::new().render().expect("valid"), "");
        assert!(KernelCmdline::new().is_empty());
    }

    #[test]
    fn rejects_invalid_names() {
        for name in ["", "a b", "a=b", "a\"b", "a\nb", "ä"] {
            assert_eq!(
                KernelCmdline::new().push_flag(name).map(|_| ()),
                Err(CmdlineError::InvalidName(name.to_owned())),
                "{name:?}"
            );
        }
    }

    #[test]
    fn rejects_values_the_kernel_cannot_quote() {
        for value in ["a\"b", "a\nb", "a\tb", "a\0b"] {
            assert!(
                matches!(
                    KernelCmdline::new().push("x", value),
                    Err(CmdlineError::InvalidValue { .. })
                ),
                "{value:?}"
            );
        }
        // `=` inside a value is fine: `root=PARTUUID=…`.
        assert!(KernelCmdline::new().push("root", "PARTUUID=1234").is_ok());
    }

    #[test]
    fn get_and_contains() {
        let cmdline = KernelCmdline::new()
            .with("a", "1")
            .and_then(|c| c.with_flag("b"))
            .and_then(|c| c.with("a", "2"))
            .expect("valid");
        assert!(cmdline.contains("a"));
        assert!(!cmdline.contains("c"));
        assert_eq!(cmdline.get("a"), Some(Some("2")));
        assert_eq!(cmdline.get("b"), Some(None));
        assert_eq!(cmdline.get("c"), None);
    }

    #[test]
    fn guest_defaults() {
        let cmdline = KernelCmdline::guest_defaults();
        assert_eq!(
            cmdline.render().expect("valid"),
            "panic=-1 rcupdate.rcu_expedited=1"
        );
        // Every default passes the same checks as a pushed parameter.
        for param in &cmdline.params {
            check_name(&param.name).expect("valid name");
            if let Some(value) = &param.value {
                check_value(&param.name, value).expect("valid value");
            }
        }
    }

    #[test]
    fn erofs_root() {
        let mut cmdline = KernelCmdline::guest_defaults();
        cmdline.push_erofs_root();
        assert_eq!(
            cmdline.render().expect("valid"),
            "panic=-1 rcupdate.rcu_expedited=1 root=/dev/vda rootfstype=erofs ro"
        );
        for param in &cmdline.params {
            check_name(&param.name).expect("valid name");
            if let Some(value) = &param.value {
                check_value(&param.name, value).expect("valid value");
            }
        }
    }

    #[test]
    fn push_default_keeps_an_explicit_value() {
        let mut cmdline = KernelCmdline::new()
            .with("console", "ttyS0")
            .expect("valid");
        cmdline.push_default("console", "hvc0").expect("valid");
        cmdline.push_default("panic", "-1").expect("valid");
        assert_eq!(cmdline.to_string(), "console=ttyS0 panic=-1");
    }

    #[test]
    fn render_enforces_the_length_limit() {
        let fits = KernelCmdline::new()
            .with("x", &"a".repeat(MAX_CMDLINE_LEN - 2))
            .expect("valid");
        assert_eq!(fits.render().expect("fits").len(), MAX_CMDLINE_LEN);
        let too_long = KernelCmdline::new()
            .with("x", &"a".repeat(MAX_CMDLINE_LEN - 1))
            .expect("valid");
        assert_eq!(
            too_long.render(),
            Err(CmdlineError::TooLong {
                len: MAX_CMDLINE_LEN + 1
            })
        );
    }
}
