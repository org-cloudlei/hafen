//! Virtualization.framework backend (macOS 14+, Apple Silicon; ADR-004).
//!
//! Threading: every `VZVirtualMachine` is created with its own serial dispatch queue and is only
//! touched from closures that run on that queue (`VzVm::on_queue`). Completion handlers and the
//! delegate run on the same queue and report back through channels, so callers block without
//! polling. Never call into a `VzVm` from its own queue: that would deadlock.
//!
//! The process needs the `com.apple.security.virtualization` entitlement (`cargo xtask sign`),
//! otherwise starting a VM fails with a backend error that names the entitlement.

mod delegate;

use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSError, NSFileHandle, NSString, NSURL};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZFileHandleSerialPortAttachment, VZLinuxBootLoader,
    VZMACAddress, VZNATNetworkDeviceAttachment, VZNetworkDeviceAttachment,
    VZNetworkDeviceConfiguration, VZSharedDirectory, VZSingleDirectoryShare,
    VZVirtioBlockDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioFileSystemDeviceConfiguration,
    VZVirtioNetworkDeviceConfiguration, VZVirtioSocketConnection, VZVirtioSocketDevice,
    VZVirtioSocketDeviceConfiguration, VZVirtioTraditionalMemoryBalloonDeviceConfiguration,
    VZVirtualMachine, VZVirtualMachineConfiguration, VZVirtualMachineState,
};

use self::delegate::{Delegate, StopSignal};
use crate::config::MIB;
use crate::{
    ConsoleOutput, Hypervisor, Limits, Network, StopReason, VirtualMachine, VmConfig, VmState,
    VmmError, VsockStream,
};

/// Console device of this backend inside a Linux guest (virtio-console).
pub const CONSOLE_DEVICE: &str = "hvc0";

/// Upper bound for a single start, stop, pause, resume or connect. A VM stop also wakes
/// pending connects in case Virtualization.framework never calls their completion handler.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

/// The Virtualization.framework hypervisor.
#[derive(Debug)]
pub struct VzHypervisor {
    _private: (),
}

impl VzHypervisor {
    /// Fails if this Mac cannot run VMs (for example inside a VM without nested
    /// virtualization).
    pub fn new() -> Result<Self, VmmError> {
        // SAFETY: a class property without arguments; callable from any thread.
        if unsafe { VZVirtualMachine::isSupported() } {
            Ok(Self { _private: () })
        } else {
            Err(VmmError::Unsupported(
                "Virtualization.framework reports that this host cannot run VMs".into(),
            ))
        }
    }
}

impl Hypervisor for VzHypervisor {
    type Vm = VzVm;

    fn limits(&self) -> Limits {
        // SAFETY: class properties without arguments; callable from any thread.
        let (min_cpus, max_cpus, min_memory, max_memory) = unsafe {
            (
                VZVirtualMachineConfiguration::minimumAllowedCPUCount(),
                VZVirtualMachineConfiguration::maximumAllowedCPUCount(),
                VZVirtualMachineConfiguration::minimumAllowedMemorySize(),
                VZVirtualMachineConfiguration::maximumAllowedMemorySize(),
            )
        };
        Limits {
            min_cpus: u32::try_from(min_cpus).unwrap_or(u32::MAX),
            max_cpus: u32::try_from(max_cpus).unwrap_or(u32::MAX),
            min_memory_mib: min_memory.div_ceil(MIB),
            max_memory_mib: max_memory / MIB,
        }
    }

    fn create_vm(&self, config: &VmConfig) -> Result<VzVm, VmmError> {
        config.validate(&self.limits())?;
        let files = Files::open(config)?;
        let mut cmdline = config.boot.cmdline.clone();
        if config.console != ConsoleOutput::None {
            cmdline
                .push_default("console", CONSOLE_DEVICE)
                .map_err(crate::ConfigError::from)?;
        }
        let cmdline = cmdline.render().map_err(crate::ConfigError::from)?;

        let queue = DispatchQueue::new("dev.hafen.vmm.vm", DispatchQueueAttr::SERIAL);
        let stop = Arc::new(StopSignal::default());
        let mut created = None;
        queue.exec_sync(|| {
            created = Some(build_machine(config, files, &cmdline, &queue, &stop));
        });
        let machine = created.expect("exec_sync runs the closure before it returns")?;
        Ok(VzVm {
            queue,
            machine: Some(machine),
            stop,
        })
    }
}

/// Files of a configuration, checked and opened before touching the framework, so that a
/// missing kernel is a clear error instead of a generic validation failure.
struct Files {
    kernel: PathBuf,
    initrd: Option<PathBuf>,
    disks: Vec<(PathBuf, bool)>,
    /// `(tag, canonical directory, read-only)`.
    shares: Vec<(String, PathBuf, bool)>,
    console: Option<OwnedFd>,
}

impl Files {
    fn open(config: &VmConfig) -> Result<Self, VmmError> {
        let kernel = existing_file("kernel", &config.boot.kernel)?;
        let initrd = config
            .boot
            .initrd
            .as_deref()
            .map(|p| existing_file("initrd", p))
            .transpose()?;
        let disks = config
            .disks
            .iter()
            .map(|d| Ok((existing_file("disk", &d.path)?, d.read_only)))
            .collect::<Result<_, VmmError>>()?;
        let shares = config
            .shares
            .iter()
            .map(|s| Ok((s.tag.clone(), existing_dir(&s.path)?, s.read_only)))
            .collect::<Result<_, VmmError>>()?;
        let console = match &config.console {
            ConsoleOutput::None => None,
            ConsoleOutput::File(path) => Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|source| VmmError::File {
                        what: "console",
                        path: path.clone(),
                        source,
                    })?
                    .into(),
            ),
            ConsoleOutput::Stderr => Some(io::stderr().as_fd().try_clone_to_owned()?),
        };
        Ok(Self {
            kernel,
            initrd,
            disks,
            shares,
            console,
        })
    }
}

/// Canonical path of an existing regular file.
fn existing_file(what: &'static str, path: &Path) -> Result<PathBuf, VmmError> {
    let file_error = |source| VmmError::File {
        what,
        path: path.to_owned(),
        source,
    };
    let canonical = fs::canonicalize(path).map_err(file_error)?;
    if !fs::metadata(&canonical).map_err(file_error)?.is_file() {
        return Err(file_error(io::Error::other("not a regular file")));
    }
    if canonical.to_str().is_none() {
        return Err(file_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not valid UTF-8",
        )));
    }
    Ok(canonical)
}

/// Canonical path of an existing directory (a share).
fn existing_dir(path: &Path) -> Result<PathBuf, VmmError> {
    let file_error = |source| VmmError::File {
        what: "shared directory",
        path: path.to_owned(),
        source,
    };
    let canonical = fs::canonicalize(path).map_err(file_error)?;
    if !fs::metadata(&canonical).map_err(file_error)?.is_dir() {
        return Err(file_error(io::Error::other("not a directory")));
    }
    if canonical.to_str().is_none() {
        return Err(file_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not valid UTF-8",
        )));
    }
    Ok(canonical)
}

fn file_url(path: &Path) -> Retained<NSURL> {
    let path = path
        .to_str()
        .expect("existing_file only accepts UTF-8 paths");
    NSURL::fileURLWithPath(&NSString::from_str(path))
}

/// File URL for a saved state, which may not exist yet (save) or must exist (restore; the
/// framework reports a missing file).
fn state_url(path: &Path) -> Result<QueueBound<Retained<NSURL>>, VmmError> {
    let absolute = std::path::absolute(path).map_err(|source| VmmError::File {
        what: "state",
        path: path.to_owned(),
        source,
    })?;
    let Some(text) = absolute.to_str() else {
        return Err(VmmError::File {
            what: "state",
            path: path.to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8"),
        });
    };
    Ok(QueueBound(NSURL::fileURLWithPath(&NSString::from_str(
        text,
    ))))
}

fn ns_error_message(error: &NSError) -> String {
    let description = error.localizedDescription().to_string();
    match error.localizedFailureReason() {
        Some(reason) if !description.contains(&reason.to_string()) => {
            format!("{description} ({reason})")
        }
        _ => description,
    }
}

fn backend_error(operation: &'static str, error: &NSError) -> VmmError {
    VmmError::Backend {
        operation,
        message: ns_error_message(error),
    }
}

/// The virtio-net device for `network`, if any. Must run on the VM's queue, like
/// [`build_machine`].
fn network_device(
    network: Network,
) -> Result<Option<Retained<VZNetworkDeviceConfiguration>>, VmmError> {
    // SAFETY: as in `build_machine`, which calls this on the VM's queue: the objects are created
    // here and only handed to the framework's configuration; all arguments are valid objects.
    unsafe {
        let (attachment, mac): (Retained<VZNetworkDeviceAttachment>, _) = match network {
            Network::None => return Ok(None),
            Network::Nat { mac } => (
                Retained::into_super(VZNATNetworkDeviceAttachment::new()),
                mac,
            ),
        };
        let device = VZVirtioNetworkDeviceConfiguration::new();
        device.setAttachment(Some(&attachment));
        if let Some(mac) = mac {
            // `MacAddress` only holds valid addresses, so VZ never refuses the text.
            let mac = VZMACAddress::initWithString(
                VZMACAddress::alloc(),
                &NSString::from_str(&mac.to_string()),
            )
            .ok_or_else(|| VmmError::Backend {
                operation: "set the MAC address",
                message: format!("VZ refused {mac}"),
            })?;
            device.setMACAddress(&mac);
        }
        Ok(Some(Retained::into_super(device)))
    }
}

/// Builds the framework configuration and the VM. Must run on `queue`.
fn build_machine(
    config: &VmConfig,
    files: Files,
    cmdline: &str,
    queue: &DispatchQueue,
    stop: &Arc<StopSignal>,
) -> Result<QueueBound<Machine>, VmmError> {
    // SAFETY: we run on `queue`, the queue the VM is created with. The configuration objects are
    // created here, passed only to the framework and not shared with other threads. All
    // arguments are valid objects; file handles take ownership of their descriptors.
    unsafe {
        let boot = VZLinuxBootLoader::initWithKernelURL(
            VZLinuxBootLoader::alloc(),
            &file_url(&files.kernel),
        );
        boot.setCommandLine(&NSString::from_str(cmdline));
        if let Some(initrd) = &files.initrd {
            boot.setInitialRamdiskURL(Some(&file_url(initrd)));
        }

        let vz = VZVirtualMachineConfiguration::new();
        vz.setBootLoader(Some(&boot));
        vz.setCPUCount(usize::try_from(config.cpus).unwrap_or(usize::MAX));
        vz.setMemorySize(config.memory_bytes());

        if let Some(fd) = files.console {
            let handle = NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                NSFileHandle::alloc(),
                fd.into_raw_fd(),
                true,
            );
            let attachment =
                VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                    VZFileHandleSerialPortAttachment::alloc(),
                    None,
                    Some(&handle),
                );
            let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
            serial.setAttachment(Some(&attachment));
            vz.setSerialPorts(&NSArray::from_slice(&[&**serial]));
        }

        let mut disks = Vec::with_capacity(files.disks.len());
        for (path, read_only) in &files.disks {
            let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(path),
                *read_only,
            )
            .map_err(|e| backend_error("attach disk", &e))?;
            disks.push(VZVirtioBlockDeviceConfiguration::initWithAttachment(
                VZVirtioBlockDeviceConfiguration::alloc(),
                &attachment,
            ));
        }
        let disks: Vec<_> = disks.iter().map(|d| &***d).collect();
        vz.setStorageDevices(&NSArray::from_slice(&disks));

        if config.vsock {
            let vsock = VZVirtioSocketDeviceConfiguration::new();
            vz.setSocketDevices(&NSArray::from_slice(&[&**vsock]));
        }
        if let Some(network) = network_device(config.network)? {
            vz.setNetworkDevices(&NSArray::from_slice(&[&*network]));
        }
        let mut shares = Vec::with_capacity(files.shares.len());
        for (tag, path, read_only) in &files.shares {
            let directory = VZSharedDirectory::initWithURL_readOnly(
                VZSharedDirectory::alloc(),
                &file_url(path),
                *read_only,
            );
            let share = VZSingleDirectoryShare::initWithDirectory(
                VZSingleDirectoryShare::alloc(),
                &directory,
            );
            let device = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                VZVirtioFileSystemDeviceConfiguration::alloc(),
                &NSString::from_str(tag),
            );
            device.setShare(Some(&share));
            shares.push(device);
        }
        let shares: Vec<_> = shares.iter().map(|d| &***d).collect();
        vz.setDirectorySharingDevices(&NSArray::from_slice(&shares));

        if config.entropy {
            let entropy = VZVirtioEntropyDeviceConfiguration::new();
            vz.setEntropyDevices(&NSArray::from_slice(&[&**entropy]));
        }
        if config.memory_balloon {
            let balloon = VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new();
            vz.setMemoryBalloonDevices(&NSArray::from_slice(&[&**balloon]));
        }

        vz.validateWithError()
            .map_err(|e| backend_error("validate configuration", &e))?;

        let vm =
            VZVirtualMachine::initWithConfiguration_queue(VZVirtualMachine::alloc(), &vz, queue);
        let delegate = Delegate::new(Arc::clone(stop));
        vm.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Ok(QueueBound(Machine { vm, delegate }))
    }
}

/// The framework objects of one VM.
struct Machine {
    vm: Retained<VZVirtualMachine>,
    /// The VM holds its delegate weakly; this keeps it alive.
    #[expect(dead_code, reason = "only held to keep the delegate alive")]
    delegate: Retained<Delegate>,
}

/// Framework objects that may only be used on their VM's dispatch queue.
struct QueueBound<T>(T);

// SAFETY: the wrapped objects are only dereferenced inside closures that `VzVm::on_queue` runs on
// the VM's serial queue, which is the threading rule of Virtualization.framework. Other threads
// only move the (reference-counted) pointers around, and the final release happens on the queue,
// too (see `Drop for VzVm`).
unsafe impl<T> Send for QueueBound<T> {}
// SAFETY: see `Send`; shared references never reach the objects outside the queue.
unsafe impl<T> Sync for QueueBound<T> {}

impl<T> QueueBound<T> {
    /// The wrapped object. Only call this on the VM's queue. (A method, not `.0`: closures
    /// capture single fields, which would move the non-`Send` object out of the wrapper.)
    fn get(&self) -> &T {
        &self.0
    }
}

/// A VM of the [`VzHypervisor`].
pub struct VzVm {
    queue: DispatchRetained<DispatchQueue>,
    /// `None` only while dropping.
    machine: Option<QueueBound<Machine>>,
    stop: Arc<StopSignal>,
}

impl std::fmt::Debug for VzVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VzVm").finish_non_exhaustive()
    }
}

impl VzVm {
    /// Runs `f` synchronously on the VM's queue.
    fn on_queue<R: Send>(&self, f: impl FnOnce(&VZVirtualMachine) -> R + Send) -> R {
        let machine = self
            .machine
            .as_ref()
            .expect("the machine lives until the VM is dropped");
        let mut result = None;
        self.queue.exec_sync(|| result = Some(f(&machine.0.vm)));
        result.expect("exec_sync runs the closure before it returns")
    }

    /// Starts an asynchronous framework operation on the queue and waits for its completion
    /// handler. `allowed` checks the state first so the error names the state.
    fn complete(
        &self,
        operation: &'static str,
        allowed: impl FnOnce(&VZVirtualMachine) -> bool + Send,
        call: impl FnOnce(&VZVirtualMachine, &DynBlock<dyn Fn(*mut NSError)>) + Send,
    ) -> Result<(), VmmError> {
        let receiver = self.on_queue(|vm| {
            if !allowed(vm) {
                return Err(VmmError::InvalidState {
                    operation,
                    state: state_of(vm),
                });
            }
            let (sender, receiver) = mpsc::sync_channel(1);
            let handler = RcBlock::new(move |error: *mut NSError| {
                // SAFETY: the framework passes nil or a valid NSError that outlives the call.
                let result = match unsafe { error.as_ref() } {
                    None => Ok(()),
                    Some(error) => Err(backend_error(operation, error)),
                };
                // The receiver is gone if the caller timed out; nothing is left to report to.
                let _ = sender.try_send(result);
            });
            call(vm, &handler);
            Ok(receiver)
        })?;
        wait(operation, &receiver)
    }
}

fn wait<T>(
    operation: &'static str,
    receiver: &mpsc::Receiver<Result<T, VmmError>>,
) -> Result<T, VmmError> {
    match receiver.recv_timeout(OPERATION_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(VmmError::Timeout {
            operation,
            timeout: OPERATION_TIMEOUT,
        }),
        Err(RecvTimeoutError::Disconnected) => Err(VmmError::Backend {
            operation,
            message: "the completion handler was released without being called".into(),
        }),
    }
}

/// Reads the state. Must run on the VM's queue.
fn state_of(vm: &VZVirtualMachine) -> VmState {
    // SAFETY: only called from closures that run on the VM's queue.
    map_state(unsafe { vm.state() })
}

fn map_state(state: VZVirtualMachineState) -> VmState {
    match state {
        VZVirtualMachineState::Stopped => VmState::Stopped,
        VZVirtualMachineState::Running => VmState::Running,
        VZVirtualMachineState::Paused => VmState::Paused,
        VZVirtualMachineState::Starting => VmState::Starting,
        VZVirtualMachineState::Pausing => VmState::Pausing,
        VZVirtualMachineState::Resuming => VmState::Resuming,
        VZVirtualMachineState::Stopping => VmState::Stopping,
        VZVirtualMachineState::Saving => VmState::Saving,
        VZVirtualMachineState::Restoring => VmState::Restoring,
        // `Error` and states added by future macOS versions.
        _ => VmState::Error,
    }
}

impl VirtualMachine for VzVm {
    fn start(&self) -> Result<(), VmmError> {
        self.stop.reset();
        self.complete(
            "start",
            // SAFETY: `complete` runs this on the VM's queue.
            |vm| unsafe { vm.canStart() },
            // SAFETY: runs on the VM's queue; the framework copies the completion block.
            |vm, handler| unsafe { vm.startWithCompletionHandler(handler) },
        )
    }

    fn stop(&self) -> Result<(), VmmError> {
        self.complete(
            "stop",
            // SAFETY: `complete` runs this on the VM's queue.
            |vm| unsafe { vm.canStop() },
            // SAFETY: runs on the VM's queue; the framework copies the completion block.
            |vm, handler| unsafe { vm.stopWithCompletionHandler(handler) },
        )?;
        self.stop.set(StopReason::Host);
        Ok(())
    }

    fn pause(&self) -> Result<(), VmmError> {
        self.complete(
            "pause",
            // SAFETY: `complete` runs this on the VM's queue.
            |vm| unsafe { vm.canPause() },
            // SAFETY: runs on the VM's queue; the framework copies the completion block.
            |vm, handler| unsafe { vm.pauseWithCompletionHandler(handler) },
        )
    }

    fn resume(&self) -> Result<(), VmmError> {
        self.complete(
            "resume",
            // SAFETY: `complete` runs this on the VM's queue.
            |vm| unsafe { vm.canResume() },
            // SAFETY: runs on the VM's queue; the framework copies the completion block.
            |vm, handler| unsafe { vm.resumeWithCompletionHandler(handler) },
        )
    }

    fn state(&self) -> VmState {
        self.on_queue(state_of)
    }

    fn save_state(&self, path: &Path) -> Result<(), VmmError> {
        let url = state_url(path)?;
        self.complete(
            "save state",
            |vm| state_of(vm) == VmState::Paused,
            // SAFETY: runs on the VM's queue; the framework copies the completion block and
            // retains the URL.
            move |vm, handler| unsafe {
                vm.saveMachineStateToURL_completionHandler(url.get(), handler);
            },
        )
    }

    fn restore_state(&self, path: &Path) -> Result<(), VmmError> {
        let url = state_url(path)?;
        self.stop.reset();
        self.complete(
            "restore state",
            |vm| state_of(vm) == VmState::Stopped,
            // SAFETY: runs on the VM's queue; the framework copies the completion block and
            // retains the URL.
            move |vm, handler| unsafe {
                vm.restoreMachineStateFromURL_completionHandler(url.get(), handler);
            },
        )
    }

    fn wait_for_stop(&self, timeout: Option<Duration>) -> Result<StopReason, VmmError> {
        self.stop.wait(timeout).ok_or(VmmError::Timeout {
            operation: "wait for stop",
            timeout: timeout.unwrap_or_default(),
        })
    }

    fn connect_vsock(&self, port: u32) -> Result<VsockStream, VmmError> {
        const OPERATION: &str = "vsock connect";
        let receiver = self.on_queue(|vm| {
            let state = state_of(vm);
            if state != VmState::Running {
                return Err(VmmError::InvalidState {
                    operation: OPERATION,
                    state,
                });
            }
            // SAFETY: runs on the VM's queue.
            let devices = unsafe { vm.socketDevices() };
            let Some(device) = devices
                .firstObject()
                .and_then(|d| d.downcast::<VZVirtioSocketDevice>().ok())
            else {
                return Err(VmmError::NoVsock);
            };
            let (sender, receiver) = mpsc::sync_channel(1);
            let sender = Arc::new(sender);
            self.stop.connecting(&sender)?;
            let handler = RcBlock::new(
                move |connection: *mut VZVirtioSocketConnection, error: *mut NSError| {
                    // SAFETY: the framework passes nil or valid objects that outlive the call.
                    let (connection, error) = unsafe { (connection.as_ref(), error.as_ref()) };
                    let result = match (connection, error) {
                        (Some(connection), _) => {
                            // SAFETY: the connection owns the descriptor and keeps it open while
                            // it is alive, which covers this borrow. It closes its descriptor when
                            // it is released, so we keep a duplicate.
                            let fd = unsafe { BorrowedFd::borrow_raw(connection.fileDescriptor()) };
                            fd.try_clone_to_owned()
                                .map(VsockStream::from_fd)
                                .map_err(VmmError::from)
                        }
                        (None, Some(error)) => Err(backend_error(OPERATION, error)),
                        (None, None) => Err(VmmError::Backend {
                            operation: OPERATION,
                            message: "neither a connection nor an error".into(),
                        }),
                    };
                    // The receiver is gone if the caller timed out.
                    let _ = sender.try_send(result);
                },
            );
            // SAFETY: runs on the VM's queue; the framework copies the block.
            unsafe { device.connectToPort_completionHandler(port, &handler) };
            Ok(receiver)
        })?;
        wait(OPERATION, &receiver)
    }
}

impl Drop for VzVm {
    fn drop(&mut self) {
        let running = self
            .machine
            .is_some()
            // SAFETY: `on_queue` runs the closure on the VM's queue.
            && self.on_queue(|vm| unsafe { vm.canStop() });
        if running {
            // Best effort: a VM must not outlive its handle.
            let _ = self.stop();
        }
        // Release the framework objects on their queue.
        let machine = self.machine.take();
        self.queue.exec_sync(move || drop(machine));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_framework_state() {
        let cases = [
            (VZVirtualMachineState::Stopped, VmState::Stopped),
            (VZVirtualMachineState::Running, VmState::Running),
            (VZVirtualMachineState::Paused, VmState::Paused),
            (VZVirtualMachineState::Error, VmState::Error),
            (VZVirtualMachineState::Starting, VmState::Starting),
            (VZVirtualMachineState::Pausing, VmState::Pausing),
            (VZVirtualMachineState::Resuming, VmState::Resuming),
            (VZVirtualMachineState::Stopping, VmState::Stopping),
            (VZVirtualMachineState::Saving, VmState::Saving),
            (VZVirtualMachineState::Restoring, VmState::Restoring),
            (VZVirtualMachineState(99), VmState::Error),
        ];
        for (framework, ours) in cases {
            assert_eq!(map_state(framework), ours, "{framework:?}");
        }
    }

    #[test]
    fn limits_are_sane() {
        let Ok(hypervisor) = VzHypervisor::new() else {
            return; // e.g. CI runners that are VMs themselves
        };
        let limits = hypervisor.limits();
        assert!(limits.min_cpus >= 1 && limits.min_cpus <= limits.max_cpus);
        assert!(limits.min_memory_mib >= 1 && limits.min_memory_mib <= limits.max_memory_mib);
    }

    #[test]
    fn missing_kernel_is_a_file_error() {
        let Ok(hypervisor) = VzHypervisor::new() else {
            return;
        };
        let config = VmConfig::new(crate::BootConfig::new("/nonexistent/hafen/Image"));
        let error = hypervisor
            .create_vm(&config)
            .expect_err("kernel is missing");
        assert!(
            matches!(error, VmmError::File { what: "kernel", .. }),
            "{error}"
        );
    }

    #[test]
    fn shared_directories_must_be_directories() {
        let error = existing_dir(Path::new("/etc/hosts")).expect_err("a file");
        assert!(matches!(
            error,
            VmmError::File {
                what: "shared directory",
                ..
            }
        ));
        assert!(existing_dir(Path::new("/nonexistent/hafen")).is_err());
        assert_eq!(
            existing_dir(Path::new("/tmp")).expect("a directory"),
            Path::new("/private/tmp"),
            "canonical"
        );
    }

    #[test]
    fn directories_are_not_files() {
        let error = existing_file("initrd", Path::new("/")).expect_err("a directory");
        assert!(matches!(error, VmmError::File { what: "initrd", .. }));
    }
}
