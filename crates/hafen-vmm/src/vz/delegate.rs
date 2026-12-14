//! `VZVirtualMachineDelegate` that records why the VM stopped.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSError, NSObjectProtocol};
use objc2_virtualization::{VZVirtualMachine, VZVirtualMachineDelegate};

use crate::StopReason;

/// The stop reason of the current run, shared between the delegate (on the VM queue) and threads
/// waiting in `wait_for_stop`.
#[derive(Debug, Default)]
pub(super) struct StopSignal {
    reason: Mutex<Option<StopReason>>,
    changed: Condvar,
}

impl StopSignal {
    fn lock(&self) -> MutexGuard<'_, Option<StopReason>> {
        // The guarded data is a plain value; a panic elsewhere cannot leave it inconsistent.
        self.reason.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records the first stop reason of a run and wakes all waiters.
    pub(super) fn set(&self, reason: StopReason) {
        let mut current = self.lock();
        if current.is_none() {
            *current = Some(reason);
            self.changed.notify_all();
        }
    }

    /// Forgets the previous run before a new start.
    pub(super) fn reset(&self) {
        *self.lock() = None;
    }

    /// Waits for a stop reason. `None` if `timeout` passed first.
    pub(super) fn wait(&self, timeout: Option<Duration>) -> Option<StopReason> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut current = self.lock();
        loop {
            if let Some(reason) = current.as_ref() {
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
    use std::thread;

    use super::*;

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
