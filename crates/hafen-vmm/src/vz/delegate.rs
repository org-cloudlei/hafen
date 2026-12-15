//! `VZVirtualMachineDelegate` that records why the VM stopped.

use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSError, NSObjectProtocol};
use objc2_virtualization::{VZVirtualMachine, VZVirtualMachineDelegate};

use crate::{StopReason, VmState, VmmError, VsockStream};

type Dial = SyncSender<Result<VsockStream, VmmError>>;

#[derive(Debug, Default)]
struct Run {
    reason: Option<StopReason>,
    /// Only the framework callback owns the sender. Releasing it must still disconnect
    /// the waiting thread even if the VM keeps running.
    connecting: Vec<Weak<Dial>>,
}

fn stopped() -> VmmError {
    VmmError::InvalidState {
        operation: "vsock connect",
        state: VmState::Stopped,
    }
}

/// The stop reason of the current run, shared between the delegate (on the VM queue) and threads
/// waiting in `wait_for_stop`.
#[derive(Debug, Default)]
pub(super) struct StopSignal {
    run: Mutex<Run>,
    changed: Condvar,
}

impl StopSignal {
    fn lock(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A stop during boot can leave a vsock connect without a completion callback.
    /// Register under the same lock as the stop reason so neither ordering loses a wakeup.
    pub(super) fn connecting(&self, sender: &Arc<Dial>) -> Result<(), VmmError> {
        let mut current = self.lock();
        if current.reason.is_some() {
            return Err(stopped());
        }
        current.connecting.retain(|dial| dial.strong_count() > 0);
        current.connecting.push(Arc::downgrade(sender));
        Ok(())
    }

    /// Records the first stop reason of a run and wakes all waiters.
    pub(super) fn set(&self, reason: StopReason) {
        let mut current = self.lock();
        if current.reason.is_none() {
            current.reason = Some(reason);
            self.changed.notify_all();
            for dial in current
                .connecting
                .drain(..)
                .filter_map(|dial| dial.upgrade())
            {
                // A completion that has already delivered its result wins. Never
                // block the VM's queue on a caller that has gone away.
                let _ = dial.try_send(Err(stopped()));
            }
        }
    }

    /// Forgets the previous run before a new start.
    pub(super) fn reset(&self) {
        self.lock().reason = None;
    }

    /// Waits for a stop reason. `None` if `timeout` passed first.
    pub(super) fn wait(&self, timeout: Option<Duration>) -> Option<StopReason> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut current = self.lock();
        loop {
            if let Some(reason) = current.reason.as_ref() {
                return Some(reason.clone());
            }
            current = match deadline {
                None => self
                    .changed
                    .wait(current)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    self.changed
                        .wait_timeout(current, remaining)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Delegate` does not implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "HafenVmmVzDelegate"]
    #[ivars = Arc<StopSignal>]
    pub(super) struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the method signatures match `VZVirtualMachineDelegate` exactly.
    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            self.ivars().set(StopReason::Guest);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            self.ivars()
                .set(StopReason::Error(error.localizedDescription().to_string()));
        }
    }
);

impl Delegate {
    pub(super) fn new(signal: Arc<StopSignal>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(signal);
        // SAFETY: `init` is NSObject's designated initializer and the ivars are set.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{TryRecvError, sync_channel};
    use std::thread;

    use super::*;

    #[test]
    fn stopping_cancels_pending_connects_and_rejects_late_ones() {
        let signal = StopSignal::default();
        let (one, pending) = sync_channel(1);
        let (two, completed) = sync_channel(1);
        let (one, two) = (Arc::new(one), Arc::new(two));
        signal.connecting(&one).unwrap();
        signal.connecting(&two).unwrap();
        two.try_send(Err(VmmError::NoVsock)).unwrap();

        signal.set(StopReason::Host);
        assert!(matches!(
            pending.try_recv(),
            Ok(Err(VmmError::InvalidState {
                state: VmState::Stopped,
                ..
            }))
        ));
        assert!(matches!(completed.try_recv(), Ok(Err(VmmError::NoVsock))));
        assert!(signal.connecting(&one).is_err());
        signal.reset();
        signal.connecting(&one).unwrap();
        signal.set(StopReason::Guest);
        assert!(matches!(
            pending.try_recv(),
            Ok(Err(VmmError::InvalidState { .. }))
        ));
    }

    #[test]
    fn discarded_connect_callbacks_do_not_leak_or_keep_the_channel_open() {
        let signal = StopSignal::default();
        for _ in 0..10 {
            let (sender, receiver) = sync_channel(1);
            signal.connecting(&Arc::new(sender)).unwrap();
            assert!(matches!(
                receiver.try_recv(),
                Err(TryRecvError::Disconnected)
            ));
            assert_eq!(signal.lock().connecting.len(), 1);
        }
        signal.set(StopReason::Host);
        assert!(signal.lock().connecting.is_empty());
    }

    #[test]
    fn wait_times_out_without_a_stop() {
        let signal = StopSignal::default();
        assert_eq!(signal.wait(Some(Duration::from_millis(10))), None);
    }

    #[test]
    fn first_reason_wins_until_reset() {
        let signal = StopSignal::default();
        signal.set(StopReason::Guest);
        signal.set(StopReason::Host);
        assert_eq!(signal.wait(Some(Duration::ZERO)), Some(StopReason::Guest));
        signal.reset();
        assert_eq!(signal.wait(Some(Duration::ZERO)), None);
    }

    #[test]
    fn wakes_a_waiting_thread() {
        let signal = Arc::new(StopSignal::default());
        let waiter = thread::spawn({
            let signal = Arc::clone(&signal);
            move || signal.wait(None)
        });
        signal.set(StopReason::Host);
        assert_eq!(waiter.join().expect("no panic"), Some(StopReason::Host));
    }

    #[test]
    fn delegate_reports_guest_stop() {
        let signal = Arc::new(StopSignal::default());
        let delegate = Delegate::new(Arc::clone(&signal));
        delegate.ivars().set(StopReason::Guest);
        assert_eq!(signal.wait(Some(Duration::ZERO)), Some(StopReason::Guest));
    }
}
