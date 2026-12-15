//! Platform-independent VM configuration and its validation.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::cmdline::{CmdlineError, KernelCmdline};

/// Bytes per MiB.
pub const MIB: u64 = 1024 * 1024;

/// Everything needed to create a VM. Backends translate it into their own device model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    /// Number of virtual CPUs.
    pub cpus: u32,
    /// Guest memory in MiB.
    pub memory_mib: u64,
    /// How the guest kernel is loaded.
    pub boot: BootConfig,
    /// Block devices, in order (`/dev/vda`, `/dev/vdb`, … in a Linux guest).
    pub disks: Vec<DiskConfig>,
    /// Where the guest console (`hvc0`) is written.
    pub console: ConsoleOutput,
    /// virtio-vsock device. Required for the control channel to `hafen-init`.
    pub vsock: bool,
    /// virtio-rng device, so the guest does not start with an empty entropy pool.
    pub entropy: bool,
    /// virtio-balloon device, so the host can reclaim guest memory later.
    pub memory_balloon: bool,
    /// virtio-net device and how it is attached on the host.
    pub network: Network,
    /// Host directories shared with the guest over virtiofs, one device per share.
    pub shares: Vec<SharedDirectory>,
}

impl VmConfig {
    /// A configuration with sensible defaults: 2 CPUs, 1 GiB, vsock, entropy and balloon on,
    /// no disks, no console and no network device.
    #[must_use]
    pub fn new(boot: BootConfig) -> Self {
        Self {
            cpus: 2,
            memory_mib: 1024,
            boot,
            disks: Vec::new(),
            console: ConsoleOutput::None,
            vsock: true,
            entropy: true,
            memory_balloon: true,
            network: Network::None,
            shares: Vec::new(),
        }
    }

    /// Guest memory in bytes.
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        self.memory_mib.saturating_mul(MIB)
    }

    /// Checks the configuration against the limits of a hypervisor. Does not touch the file
    /// system; backends check that the files exist when they create the VM.
    pub fn validate(&self, limits: &Limits) -> Result<(), ConfigError> {
        if !(limits.min_cpus..=limits.max_cpus).contains(&self.cpus) {
            return Err(ConfigError::Cpus {
                requested: self.cpus,
                min: limits.min_cpus,
                max: limits.max_cpus,
            });
        }
        if !(limits.min_memory_mib..=limits.max_memory_mib).contains(&self.memory_mib) {
            return Err(ConfigError::Memory {
                requested_mib: self.memory_mib,
                min_mib: limits.min_memory_mib,
                max_mib: limits.max_memory_mib,
            });
        }
        if self.boot.kernel.as_os_str().is_empty() {
            return Err(ConfigError::EmptyPath("kernel"));
        }
        if self
            .boot
            .initrd
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err(ConfigError::EmptyPath("initrd"));
        }
        self.boot.cmdline.render()?;
        let mut seen = HashSet::new();
        for disk in &self.disks {
            if disk.path.as_os_str().is_empty() {
                return Err(ConfigError::EmptyPath("disk"));
            }
            if !seen.insert(&disk.path) {
                return Err(ConfigError::DuplicateDisk(disk.path.clone()));
            }
        }
        if let ConsoleOutput::File(path) = &self.console
            && path.as_os_str().is_empty()
        {
            return Err(ConfigError::EmptyPath("console"));
        }
        let mut tags = HashSet::new();
        for share in &self.shares {
            share.validate()?;
            if !tags.insert(share.tag.as_str()) {
                return Err(ConfigError::DuplicateShareTag(share.tag.clone()));
            }
        }
        Ok(())
    }
}

/// Direct kernel boot: no firmware, no boot loader in the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootConfig {
    /// Uncompressed kernel image (arm64 `Image`).
    pub kernel: PathBuf,
    /// Initial ramdisk (cpio archive, optionally compressed).
    pub initrd: Option<PathBuf>,
    /// Kernel command line. Backends add `console=` for their console device unless it is set.
    pub cmdline: KernelCmdline,
}

impl BootConfig {
    /// Boots `kernel` without an initrd and with an empty command line.
    #[must_use]
    pub fn new(kernel: impl Into<PathBuf>) -> Self {
        Self {
            kernel: kernel.into(),
            initrd: None,
            cmdline: KernelCmdline::new(),
        }
    }
}

/// A disk image attached as a virtio block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskConfig {
    /// Raw disk image.
    pub path: PathBuf,
    /// Attach the disk read-only.
    pub read_only: bool,
}

impl DiskConfig {
    /// `path`, attached read-only.
    #[must_use]
    pub fn read_only(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            read_only: true,
        }
    }
}

/// A host directory shared with the guest over virtiofs (Virtualization.framework:
/// `VZVirtioFileSystemDeviceConfiguration` with a `VZSingleDirectoryShare`).
///
/// The guest mounts it by its tag: `mount -t virtiofs <tag> <mount point>`. The file server runs
/// in the hypervisor; it decides the FUSE attribute and entry cache timeouts, the guest has no
/// mount options for them (see `crates/hafen-fs` for what Hafen tunes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDirectory {
    /// Label the guest mounts the share by: not empty, at most [`MAX_SHARE_TAG_LEN`] bytes.
    pub tag: String,
    /// The directory on the host. Must exist when the VM is created.
    pub path: PathBuf,
    /// The guest cannot change anything in the share.
    pub read_only: bool,
}

/// Longest virtiofs tag in bytes (Virtualization.framework accepts "less than 36 bytes").
pub const MAX_SHARE_TAG_LEN: usize = 35;

impl SharedDirectory {
    /// `path` under `tag`, writable by the guest.
    #[must_use]
    pub fn new(tag: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            tag: tag.into(),
            path: path.into(),
            read_only: false,
        }
    }

    /// Checks the tag and the path, without touching the file system.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.tag.is_empty()
            || self.tag.len() > MAX_SHARE_TAG_LEN
            || self
                .tag
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(ConfigError::ShareTag(self.tag.clone()));
        }
        if self.path.as_os_str().is_empty() {
            return Err(ConfigError::EmptyPath("shared directory"));
        }
        Ok(())
    }
}

/// Where the guest's root file system comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestRoot {
    /// Hafen's read-only erofs image (`cargo xtask rootfs`), attached read-only as the first
    /// disk (`/dev/vda`) and mounted by the kernel as `/`. The production boot.
    Erofs(PathBuf),
    /// An initramfs with `hafen-init` as `/init` (`cargo xtask initramfs`): the quickest way to
    /// try a new `hafen-init`, without Docker.
    Initramfs(PathBuf),
}

impl GuestRoot {
    /// Adds the root to `config`: the erofs image as disk 0 plus
    /// [`KernelCmdline::push_erofs_root`], or the initramfs as the initrd. Call it after the
    /// command line is set; other disks move up one place for an erofs root.
    pub fn apply(&self, config: &mut VmConfig) {
        match self {
            Self::Erofs(image) => {
                config.disks.insert(0, DiskConfig::read_only(image));
                config.boot.cmdline.push_erofs_root();
            }
            Self::Initramfs(initramfs) => config.boot.initrd = Some(initramfs.clone()),
        }
    }

    /// The image or initramfs path.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Erofs(path) | Self::Initramfs(path) => path,
        }
    }

    /// `erofs` or `initramfs`, for logs and benchmark results.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Erofs(_) => "erofs",
            Self::Initramfs(_) => "initramfs",
        }
    }
}

/// The VM's network device (virtio-net, `eth0` in a Linux guest).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Network {
    /// No network device.
    #[default]
    None,
    /// virtio-net behind the hypervisor's own NAT (Virtualization.framework:
    /// `VZNATNetworkDeviceAttachment`, no entitlement needed). The guest gets an address by DHCP
    /// from the host, the host reaches the guest at that address, and outgoing traffic is
    /// translated to the host's address.
    Nat {
        /// The device's MAC address; `None` picks a random one per VM. The host's DHCP server
        /// keys its leases by MAC address, so a VM that boots again with the same address gets
        /// the same guest address (and does not fill the lease pool).
        mac: Option<MacAddress>,
    },
}

/// A MAC address of a VM's network device: always unicast and locally administered, so it
/// cannot collide with a vendor-assigned address on the host's network.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddress([u8; 6]);

impl MacAddress {
    /// The address, if it is unicast and locally administered.
    pub fn new(bytes: [u8; 6]) -> Result<Self, ConfigError> {
        // Bit 0 of the first octet: group (multicast/broadcast); bit 1: locally administered.
        if bytes[0] & 0b01 != 0 || bytes[0] & 0b10 == 0 {
            return Err(ConfigError::MacAddress(Self(bytes).to_string()));
        }
        Ok(Self(bytes))
    }

    /// A unicast, locally administered address from six random bytes: the two flag bits of the
    /// first octet are set accordingly, the other 46 bits are taken as they are.
    #[must_use]
    pub fn from_random(mut bytes: [u8; 6]) -> Self {
        bytes[0] = (bytes[0] & !0b01) | 0b10;
        Self(bytes)
    }

    /// The six octets.
    #[must_use]
    pub fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddress {
    /// `02:ab:cd:ef:01:23`: lowercase hexadecimal, separated by colons.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacAddress({self})")
    }
}

impl FromStr for MacAddress {
    type Err = ConfigError;

    /// Parses six two-digit hexadecimal octets separated by colons (either case), and checks
    /// the address as [`MacAddress::new`] does.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || ConfigError::MacAddress(text.to_owned());
        let mut bytes = [0; 6];
        let mut parts = text.split(':');
        for byte in &mut bytes {
            let part = parts.next().ok_or_else(invalid)?;
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *byte = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
        }
        if parts.next().is_some() {
            return Err(invalid());
        }
        Self::new(bytes).map_err(|_| invalid())
    }
}

/// Where the guest console output goes. The host never writes to the guest console.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ConsoleOutput {
    /// No console device.
    #[default]
    None,
    /// Append to a file (created if missing).
    File(PathBuf),
    /// The standard error of the host process (for debugging).
    Stderr,
}

/// What a hypervisor supports on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Fewest virtual CPUs.
    pub min_cpus: u32,
    /// Most virtual CPUs.
    pub max_cpus: u32,
    /// Least guest memory in MiB.
    pub min_memory_mib: u64,
    /// Most guest memory in MiB.
    pub max_memory_mib: u64,
}

/// A configuration the hypervisor cannot run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// CPU count outside the supported range.
    #[error("{requested} CPUs requested, supported are {min} to {max}")]
    Cpus {
        /// Requested CPUs.
        requested: u32,
        /// Fewest supported CPUs.
        min: u32,
        /// Most supported CPUs.
        max: u32,
    },
    /// Memory size outside the supported range.
    #[error("{requested_mib} MiB of memory requested, supported are {min_mib} to {max_mib} MiB")]
    Memory {
        /// Requested memory in MiB.
        requested_mib: u64,
        /// Least supported memory in MiB.
        min_mib: u64,
        /// Most supported memory in MiB.
        max_mib: u64,
    },
    /// A required path is empty.
    #[error("the {0} path is empty")]
    EmptyPath(&'static str),
    /// The same disk image is attached twice.
    #[error("disk {} is attached more than once", .0.display())]
    DuplicateDisk(PathBuf),
    /// A share tag is empty, too long or contains whitespace or control characters.
    #[error("invalid share tag {0:?}: needs 1 to {MAX_SHARE_TAG_LEN} bytes without whitespace")]
    ShareTag(String),
    /// Two shares use the same tag.
    #[error("share tag {0:?} is used more than once")]
    DuplicateShareTag(String),
    /// A MAC address that is malformed, multicast or not locally administered.
    #[error("invalid MAC address {0:?}: needs a unicast, locally administered xx:xx:xx:xx:xx:xx")]
    MacAddress(String),
    /// The kernel command line is invalid.
    #[error(transparent)]
    Cmdline(#[from] CmdlineError),
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        min_cpus: 1,
        max_cpus: 8,
        min_memory_mib: 128,
        max_memory_mib: 16 * 1024,
    };

    fn config() -> VmConfig {
        VmConfig::new(BootConfig::new("/boot/Image"))
    }

    #[test]
    fn defaults_are_valid() {
        let config = config();
        assert_eq!(config.validate(&LIMITS), Ok(()));
        assert!(config.vsock && config.entropy && config.memory_balloon);
        assert_eq!(config.console, ConsoleOutput::None);
        assert_eq!(config.network, Network::None);
        assert_eq!(config.memory_bytes(), 1024 * MIB);
    }

    #[test]
    fn rejects_cpu_counts_outside_the_limits() {
        for cpus in [0, 9] {
            let config = VmConfig { cpus, ..config() };
            assert_eq!(
                config.validate(&LIMITS),
                Err(ConfigError::Cpus {
                    requested: cpus,
                    min: 1,
                    max: 8
                })
            );
        }
        for cpus in [1, 8] {
            assert_eq!(VmConfig { cpus, ..config() }.validate(&LIMITS), Ok(()));
        }
    }

    #[test]
    fn rejects_memory_outside_the_limits() {
        for memory_mib in [127, 16 * 1024 + 1] {
            let config = VmConfig {
                memory_mib,
                ..config()
            };
            assert!(matches!(
                config.validate(&LIMITS),
                Err(ConfigError::Memory { requested_mib, .. }) if requested_mib == memory_mib
            ));
        }
    }

    #[test]
    fn memory_bytes_saturates() {
        let config = VmConfig {
            memory_mib: u64::MAX,
            ..config()
        };
        assert_eq!(config.memory_bytes(), u64::MAX);
    }

    #[test]
    fn rejects_empty_paths() {
        let mut no_kernel = config();
        no_kernel.boot.kernel = PathBuf::new();
        assert_eq!(
            no_kernel.validate(&LIMITS),
            Err(ConfigError::EmptyPath("kernel"))
        );

        let mut no_initrd = config();
        no_initrd.boot.initrd = Some(PathBuf::new());
        assert_eq!(
            no_initrd.validate(&LIMITS),
            Err(ConfigError::EmptyPath("initrd"))
        );

        let mut no_console = config();
        no_console.console = ConsoleOutput::File(PathBuf::new());
        assert_eq!(
            no_console.validate(&LIMITS),
            Err(ConfigError::EmptyPath("console"))
        );
    }

    #[test]
    fn rejects_duplicate_disks() {
        let disk = DiskConfig {
            path: "/var/disk.img".into(),
            read_only: false,
        };
        let mut config = config();
        config.disks = vec![disk.clone(), disk];
        assert_eq!(
            config.validate(&LIMITS),
            Err(ConfigError::DuplicateDisk("/var/disk.img".into()))
        );
    }

    #[test]
    fn validates_shares() {
        let mut config = config();
        config.shares = vec![
            SharedDirectory::new("hafen-users", "/Users"),
            SharedDirectory {
                read_only: true,
                ..SharedDirectory::new("data", "/Volumes/data")
            },
        ];
        assert_eq!(config.validate(&LIMITS), Ok(()));

        let longest = "t".repeat(MAX_SHARE_TAG_LEN);
        config.shares = vec![SharedDirectory::new(longest, "/a")];
        assert_eq!(config.validate(&LIMITS), Ok(()));

        for tag in [
            "",
            "with space",
            "tab\t",
            &"t".repeat(MAX_SHARE_TAG_LEN + 1),
        ] {
            config.shares = vec![SharedDirectory::new(tag, "/a")];
            assert_eq!(
                config.validate(&LIMITS),
                Err(ConfigError::ShareTag(tag.to_owned())),
                "{tag:?}"
            );
        }

        config.shares = vec![SharedDirectory::new("a", "")];
        assert_eq!(
            config.validate(&LIMITS),
            Err(ConfigError::EmptyPath("shared directory"))
        );

        config.shares = vec![
            SharedDirectory::new("same", "/a"),
            SharedDirectory::new("same", "/b"),
        ];
        assert_eq!(
            config.validate(&LIMITS),
            Err(ConfigError::DuplicateShareTag("same".into()))
        );
    }

    #[test]
    fn erofs_root_is_the_first_read_only_disk() {
        let mut config = config();
        config.boot.cmdline = KernelCmdline::guest_defaults();
        config.disks.push(DiskConfig {
            path: "/var/data.img".into(),
            read_only: false,
        });
        GuestRoot::Erofs("/vm/rootfs.erofs".into()).apply(&mut config);
        assert_eq!(
            config.disks,
            [
                DiskConfig::read_only("/vm/rootfs.erofs"),
                DiskConfig {
                    path: "/var/data.img".into(),
                    read_only: false,
                },
            ]
        );
        assert_eq!(config.boot.initrd, None);
        assert_eq!(config.boot.cmdline.get("root"), Some(Some("/dev/vda")));
        assert_eq!(config.boot.cmdline.get("rootfstype"), Some(Some("erofs")));
        assert_eq!(config.boot.cmdline.get("ro"), Some(None));
        assert_eq!(config.validate(&LIMITS), Ok(()));
    }

    #[test]
    fn initramfs_root_adds_no_disk_and_no_root_parameters() {
        let mut config = config();
        config.boot.cmdline = KernelCmdline::guest_defaults();
        let root = GuestRoot::Initramfs("/vm/initramfs.cpio".into());
        root.apply(&mut config);
        assert_eq!(config.boot.initrd, Some("/vm/initramfs.cpio".into()));
        assert_eq!(config.disks, []);
        assert_eq!(config.boot.cmdline, KernelCmdline::guest_defaults());
        assert_eq!(root.kind(), "initramfs");
        assert_eq!(root.path(), Path::new("/vm/initramfs.cpio"));
    }

    #[test]
    fn rejects_an_overlong_cmdline() {
        let mut config = config();
        config.boot.cmdline = KernelCmdline::new()
            .with("x", &"a".repeat(4096))
            .expect("valid parameter");
        assert!(matches!(
            config.validate(&LIMITS),
            Err(ConfigError::Cmdline(CmdlineError::TooLong { .. }))
        ));
    }

    #[test]
    fn mac_address_parses_and_formats() {
        let mac: MacAddress = "02:AB:cd:00:7f:ff".parse().expect("valid");
        assert_eq!(mac.octets(), [0x02, 0xab, 0xcd, 0x00, 0x7f, 0xff]);
        assert_eq!(mac.to_string(), "02:ab:cd:00:7f:ff");
        assert_eq!(mac.to_string().parse::<MacAddress>(), Ok(mac));
    }

    #[test]
    fn mac_address_rejects_malformed_text() {
        for text in [
            "",
            "02:ab:cd:00:7f",
            "02:ab:cd:00:7f:ff:00",
            "02:ab:cd:00:7f:f",
            "02:ab:cd:00:7f:fff",
            "02-ab-cd-00-7f-ff",
            "02:ab:cd:00:7f:fg",
            "02:ab:cd:00:7f:+f",
            " 02:ab:cd:00:7f:ff",
            "02:ab:cd:00:7f:ff\n",
        ] {
            assert_eq!(
                text.parse::<MacAddress>(),
                Err(ConfigError::MacAddress(text.to_owned())),
                "{text:?}"
            );
        }
    }

    #[test]
    fn mac_address_must_be_unicast_and_locally_administered() {
        // Universally administered (vendor) address.
        assert!(MacAddress::new([0x00, 0x1c, 0x42, 0, 0, 1]).is_err());
        assert!("00:1c:42:00:00:01".parse::<MacAddress>().is_err());
        // Multicast, locally administered or not.
        assert!(MacAddress::new([0x03, 0, 0, 0, 0, 1]).is_err());
        assert!(MacAddress::new([0x01, 0, 0, 0, 0, 1]).is_err());
        // Broadcast.
        assert!(MacAddress::new([0xff; 6]).is_err());
        assert!(MacAddress::new([0x02, 0, 0, 0, 0, 1]).is_ok());
        assert!(MacAddress::new([0xfe, 0, 0, 0, 0, 1]).is_ok());
    }

    #[test]
    fn random_mac_address_sets_only_the_flag_bits() {
        for first in [0x00, 0x01, 0x02, 0x03, 0xfc, 0xfd, 0xfe, 0xff] {
            let bytes = [first, 1, 2, 3, 4, 5];
            let mac = MacAddress::from_random(bytes);
            assert_eq!(MacAddress::new(mac.octets()), Ok(mac), "{first:#04x}");
            assert_eq!(mac.octets()[0] & 0xfc, first & 0xfc);
            assert_eq!(mac.octets()[1..], bytes[1..]);
        }
    }
}
