//! Hypervisor abstraction with backends (v1.0: Virtualization.framework, ADR-004).
//!
//! The [`Hypervisor`] and [`VirtualMachine`] traits and every type they use are
//! platform-independent: no macOS types appear in the interface, so the engine core can be
//! tested without a VM and Linux or Windows backends can follow later (`PLAN.md` chapter 6).
//!
//! Backends:
//!
//! | Backend | Platform | Module |
//! |---|---|---|
//! | Virtualization.framework | macOS 14+, Apple Silicon | `vz` (`#[cfg(target_os = "macos")]`) |
//!
//! The API is blocking. Async callers (`hafend`) run it on a blocking thread, e.g. with
//! `tokio::task::spawn_blocking`. Waiting never polls: completions arrive from the backend.

#![cfg_attr(target_os = "macos", allow(unsafe_code))]
// Every `unsafe` block needs a `// SAFETY:` comment (acceptance criterion of #15).
#![warn(clippy::undocumented_unsafe_blocks)]

pub mod cmdline;
pub mod config;
mod vsock;
#[cfg(target_os = "macos")]
pub mod vz;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use cmdline::{CmdlineError, KernelCmdline};
pub use config::{
    BootConfig, ConfigError, ConsoleOutput, DiskConfig, GuestRoot, Limits, MAX_SHARE_TAG_LEN,
    MacAddress, Network, SharedDirectory, VmConfig,
};
pub use vsock::VsockStream;

/// A hypervisor that can create VMs on this host.
pub trait Hypervisor: Send + Sync {
    /// The VM type of this backend.
    type Vm: VirtualMachine;

    /// CPU and memory limits on this host.
    fn limits(&self) -> Limits;

    /// Validates `config` and creates a stopped VM. Fails if a file is missing or the backend
    /// rejects the configuration.
    fn create_vm(&self, config: &VmConfig) -> Result<Self::Vm, VmmError>;
}

/// A VM created by a [`Hypervisor`]. Every method blocks until the operation has completed.
///
/// Dropping a running VM stops it forcefully.
pub trait VirtualMachine: Send + Sync {
    /// Boots the guest. Allowed in [`VmState::Stopped`] (also after an earlier stop).
    fn start(&self) -> Result<(), VmmError>;

    /// Stops the VM immediately, like pulling the power cord. An orderly shutdown goes through
    /// the guest control channel instead (`hafen-guest-api`, `Shutdown`).
    fn stop(&self) -> Result<(), VmmError>;

    /// Freezes all vCPUs. Allowed in [`VmState::Running`].
    fn pause(&self) -> Result<(), VmmError>;

    /// Continues a paused VM. Allowed in [`VmState::Paused`].
    fn resume(&self) -> Result<(), VmmError>;

    /// The current state.
    fn state(&self) -> VmState;

    /// Blocks until the VM has stopped since its last [`start`](Self::start), or until `timeout`
    /// passes ([`VmmError::Timeout`]). `None` waits forever.
    fn wait_for_stop(&self, timeout: Option<Duration>) -> Result<StopReason, VmmError>;

    /// Opens a stream to a vsock port the guest listens on. Fails (without retrying) if nobody
    /// listens yet, so callers retry while the guest boots.
    fn connect_vsock(&self, port: u32) -> Result<VsockStream, VmmError>;

    /// Writes the complete state of a paused VM (memory and devices) to `path`; the VM stays
    /// paused. Allowed in [`VmState::Paused`]. Together with [`stop`](Self::stop) and
    /// [`restore_state`](Self::restore_state) this lets a VM sleep without holding its memory.
    ///
    /// Open vsock streams do not survive a stop: after a restore, connect again.
    ///
    /// The default implementation fails with [`VmmError::NotSupported`].
    fn save_state(&self, path: &Path) -> Result<(), VmmError> {
        let _ = path;
        Err(VmmError::NotSupported {
            operation: "save the state of",
        })
    }

    /// Restores a state written by [`save_state`](Self::save_state) of this VM. Allowed in
    /// [`VmState::Stopped`]; on success the VM is [`VmState::Paused`] and continues with
    /// [`resume`](Self::resume).
    ///
    /// The default implementation fails with [`VmmError::NotSupported`].
    fn restore_state(&self, path: &Path) -> Result<(), VmmError> {
        let _ = path;
        Err(VmmError::NotSupported {
            operation: "restore the state of",
        })
    }
}

/// Lifecycle state of a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VmState {
    /// Not running: created, or stopped after running.
    Stopped,
    /// Booting.
    Starting,
    /// Running.
    Running,
    /// Being paused.
    Pausing,
    /// All vCPUs frozen.
    Paused,
    /// Being resumed.
    Resuming,
    /// Being stopped.
    Stopping,
    /// Saving its state to disk.
    Saving,
    /// Restoring its state from disk.
    Restoring,
    /// The hypervisor hit an internal error; the VM cannot run any more.
    Error,
}

impl VmState {
    /// Lower-case name, as used in logs and the CLI.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Resuming => "resuming",
            Self::Stopping => "stopping",
            Self::Saving => "saving",
            Self::Restoring => "restoring",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for VmState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a VM stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The guest powered off or rebooted (a reboot ends the VM, too).
    Guest,
    /// The host stopped it with [`VirtualMachine::stop`].
    Host,
    /// The hypervisor stopped it because of an error.
    Error(String),
}

/// Errors of this crate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VmmError {
    /// The configuration is invalid.
    #[error("invalid VM configuration: {0}")]
    Config(#[from] ConfigError),
    /// A file of the configuration cannot be used.
    #[error("{what} {}: {source}", path.display())]
    File {
        /// Role of the file: kernel, initrd, disk, console or state.
        what: &'static str,
        /// The path from the configuration.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The host cannot run VMs with this backend.
    #[error("virtualization is not available: {0}")]
    Unsupported(String),
    /// The operation is not allowed in the current state.
    #[error("cannot {operation} a VM that is {state}")]
    InvalidState {
        /// The rejected operation.
        operation: &'static str,
        /// The state at that moment.
        state: VmState,
    },
    /// The backend does not implement this operation.
    #[error("this hypervisor backend cannot {operation} a VM")]
    NotSupported {
        /// The rejected operation.
        operation: &'static str,
    },
    /// The VM has no vsock device (`VmConfig::vsock` was off).
    #[error("the VM has no vsock device")]
    NoVsock,
    /// The backend reported an error.
    #[error("{operation} failed: {message}")]
    Backend {
        /// The failed operation.
        operation: &'static str,
        /// The backend's description.
        message: String,
    },
    /// The operation did not complete in time.
    #[error("{operation} timed out after {timeout:?}")]
    Timeout {
        /// The operation that timed out.
        operation: &'static str,
        /// How long it waited.
        timeout: Duration,
    },
    /// An I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_names_are_lower_case() {
        assert_eq!(VmState::Running.to_string(), "running");
        assert_eq!(VmState::Error.as_str(), "error");
    }

    #[test]
    fn invalid_state_error_names_operation_and_state() {
        let error = VmmError::InvalidState {
            operation: "pause",
            state: VmState::Stopped,
        };
        assert_eq!(error.to_string(), "cannot pause a VM that is stopped");
    }

    #[test]
    fn file_error_names_role_and_path() {
        let error = VmmError::File {
            what: "kernel",
            path: "/missing/Image".into(),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        assert_eq!(error.to_string(), "kernel /missing/Image: entity not found");
    }

    /// The traits can be implemented without any platform types (acceptance criterion of #15).
    #[test]
    fn traits_are_implementable_without_a_backend() {
        struct Fake;
        struct FakeVm;
        impl Hypervisor for Fake {
            type Vm = FakeVm;
            fn limits(&self) -> Limits {
                Limits {
                    min_cpus: 1,
                    max_cpus: 1,
                    min_memory_mib: 1,
                    max_memory_mib: 1,
                }
            }
            fn create_vm(&self, config: &VmConfig) -> Result<FakeVm, VmmError> {
                config.validate(&self.limits())?;
                Ok(FakeVm)
            }
        }
        impl VirtualMachine for FakeVm {
            fn start(&self) -> Result<(), VmmError> {
                Ok(())
            }
            fn stop(&self) -> Result<(), VmmError> {
                Ok(())
            }
            fn pause(&self) -> Result<(), VmmError> {
                Err(VmmError::InvalidState {
                    operation: "pause",
                    state: self.state(),
                })
            }
            fn resume(&self) -> Result<(), VmmError> {
                Ok(())
            }
            fn state(&self) -> VmState {
                VmState::Stopped
            }
            fn wait_for_stop(&self, _: Option<Duration>) -> Result<StopReason, VmmError> {
                Ok(StopReason::Host)
            }
            fn connect_vsock(&self, _: u32) -> Result<VsockStream, VmmError> {
                Err(VmmError::NoVsock)
            }
        }

        let config = VmConfig::new(BootConfig::new("/Image"));
        assert!(matches!(
            Fake.create_vm(&config),
            Err(VmmError::Config(ConfigError::Cpus { .. }))
        ));
        let config = VmConfig {
            cpus: 1,
            memory_mib: 1,
            ..config
        };
        let vm = Fake.create_vm(&config).expect("valid config");
        assert!(matches!(vm.pause(), Err(VmmError::InvalidState { .. })));
        // Save and restore are optional for backends.
        let error = vm
            .save_state(Path::new("/state"))
            .expect_err("not implemented");
        assert_eq!(
            error.to_string(),
            "this hypervisor backend cannot save the state of a VM"
        );
        assert!(matches!(
            vm.restore_state(Path::new("/state")),
            Err(VmmError::NotSupported { .. })
        ));
    }
}
