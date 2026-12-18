//! The host half of the `FSEvents` → inotify bridge.
//!
//! A [`Bridge`] watches the shared directories with `FSEvents` and calls a notifier with the
//! guest paths that changed; `hafend` sends them to `hafen-init` (`NotifyFileChanges`), which
//! raises inotify events for them. Per batch the bridge
//!
//! 1. merges every batch that is already waiting (bursts arrive as one),
//! 2. drops paths outside the shares and under excluded paths ([`ShareMap`]),
//! 3. drops echoes and attribute-only changes ([`Debouncer`]), except where `FSEvents` asks for a
//!    rescan of a directory,
//! 4. coalesces more than [`BridgeConfig::max_batch`] paths into their directories
//!    ([`coalesce`]),
//!
//! and calls the notifier once. It runs on its own thread, which sleeps in a channel receive
//! while nothing changes: no polling, no timers.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::debounce::{Debouncer, FileState};
use crate::paths::{ShareMap, coalesce};

/// One change as the bridge sees it: an `FSEvents` event without the platform types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Host path.
    pub path: PathBuf,
    /// `FSEvents` asked for a rescan of this directory (events were coalesced or dropped).
    pub rescan: bool,
}

/// How the bridge works.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// The shares and the excluded host paths.
    pub shares: ShareMap,
    /// How long `FSEvents` coalesces a burst before delivering it.
    pub latency: Duration,
    /// Most paths per notification; more are coalesced into directories.
    pub max_batch: usize,
}

impl BridgeConfig {
    /// 50 ms latency and at most 256 paths per notification.
    #[must_use]
    pub fn new(shares: ShareMap) -> Self {
        Self {
            shares,
            latency: Duration::from_millis(50),
            max_batch: 256,
        }
    }
}

/// Turns one batch of host changes into the guest paths to notify (sorted, unique).
///
/// `state` reads a path's current state (`FileState::of` in production).
pub fn plan(
    changes: &[Change],
    config: &BridgeConfig,
    debouncer: &mut Debouncer,
    state: impl Fn(&Path) -> FileState,
) -> Vec<String> {
    let mut guest = BTreeSet::new();
    for change in changes {
        let Some(path) = config.shares.to_guest(&change.path) else {
            continue;
        };
        let current = state(&change.path);
        if debouncer.should_forward(&change.path, current) || change.rescan {
            guest.insert(path);
        }
    }
    let roots: Vec<PathBuf> = config.shares.guest_roots().map(Path::to_owned).collect();
    coalesce(guest, &roots, config.max_batch)
        .into_iter()
        // Guest paths travel as strings; FSEvents only reports UTF-8 paths anyway.
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect()
}

/// Receives batches until the channel closes; hands every batch to `invalidate` first, then
/// calls `notify` for each non-empty plan.
fn run<T>(
    receiver: &Receiver<Vec<T>>,
    into_change: impl Fn(T) -> Change,
    config: &BridgeConfig,
    mut invalidate: impl FnMut(&[Change]),
    mut notify: impl FnMut(Vec<String>) -> Result<(), String>,
) {
    let mut debouncer = Debouncer::new();
    let mut failing = false;
    while let Ok(batch) = receiver.recv() {
        let changes: Vec<Change> = batch
            .into_iter()
            .chain(receiver.try_iter().flatten())
            .map(&into_change)
            .collect();
        // Caches first (all changes, echoes and attribute changes included), so a watcher that
        // reacts to the event below already reads the new state.
        invalidate(&changes);
        let paths = plan(&changes, config, &mut debouncer, FileState::of);
        if paths.is_empty() {
            continue;
        }
        let count = paths.len();
        match notify(paths) {
            Ok(()) => {
                if failing {
                    tracing::info!("file change notifications reach the guest again");
                    failing = false;
                }
                tracing::trace!(count, "file changes forwarded");
            }
            Err(error) => {
                if !failing {
                    tracing::warn!(%error, count, "cannot forward file changes to the guest");
                    failing = true;
                }
            }
        }
    }
}

/// A running bridge. Stops (and joins its thread) when dropped.
#[derive(Debug)]
pub struct Bridge {
    #[cfg(target_os = "macos")]
    stream: Option<crate::fsevents::Stream>,
    thread: Option<JoinHandle<()>>,
}

impl Bridge {
    /// Starts watching the shares in `config`; `notify` gets the guest paths of every batch of
    /// changes (on the bridge's thread) and returns an error if they did not reach the guest.
    ///
    /// # Errors
    ///
    /// If the thread or the `FSEvents` stream cannot be started, and on platforms without
    /// `FSEvents`.
    #[cfg(target_os = "macos")]
    pub fn start(
        config: BridgeConfig,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with(config, |_| {}, notify)
    }

    /// [`start`](Self::start), and `invalidate` gets every batch of host changes, unfiltered,
    /// before `notify` (the experimental FUSE server drops the guest's caches with it).
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    #[cfg(target_os = "macos")]
    pub fn start_with(
        config: BridgeConfig,
        invalidate: impl FnMut(&[Change]) + Send + 'static,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        use crate::fsevents::{self, Stream};

        // The FSEvents callback runs on a dispatch queue and only sends; the work happens on
        // the bridge thread.
        let (events, batches) = std::sync::mpsc::channel::<fsevents::Batch>();
        let stream = Stream::start(
            config.shares.host_roots(),
            config.shares.excluded(),
            config.latency,
            events,
        )?;
        let thread = std::thread::Builder::new()
            .name("hafen-fs-bridge".into())
            .spawn(move || {
                let into_change = |event: fsevents::Event| Change {
                    rescan: event.flags & fsevents::flags::MUST_SCAN_SUB_DIRS != 0,
                    path: event.path,
                };
                run(&batches, into_change, &config, invalidate, notify);
            })?;
        Ok(Self {
            stream: Some(stream),
            thread: Some(thread),
        })
    }

    /// Not available: the bridge needs `FSEvents` (macOS).
    ///
    /// # Errors
    ///
    /// Always.
    #[cfg(not(target_os = "macos"))]
    pub fn start(
        config: BridgeConfig,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with(config, |_| {}, notify)
    }

    /// Not available: the bridge needs `FSEvents` (macOS).
    ///
    /// # Errors
    ///
    /// Always.
    #[cfg(not(target_os = "macos"))]
    pub fn start_with(
        config: BridgeConfig,
        invalidate: impl FnMut(&[Change]) + Send + 'static,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        let _ = (config, invalidate, notify);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the file change bridge needs FSEvents (macOS)",
        ))
    }

    /// Runs the bridge's planning and notifying on `changes` (a test hook: no `FSEvents`).
    ///
    /// # Errors
    ///
    /// If the thread cannot be started.
    pub fn from_channel(
        changes: Receiver<Vec<Change>>,
        config: BridgeConfig,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        Self::from_channel_with(changes, config, |_| {}, notify)
    }

    /// [`from_channel`](Self::from_channel) with an `invalidate` hook (a test hook).
    ///
    /// # Errors
    ///
    /// If the thread cannot be started.
    pub fn from_channel_with(
        changes: Receiver<Vec<Change>>,
        config: BridgeConfig,
        invalidate: impl FnMut(&[Change]) + Send + 'static,
        notify: impl FnMut(Vec<String>) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        let thread = std::thread::Builder::new()
            .name("hafen-fs-bridge".into())
            .spawn(move || run(&changes, |change| change, &config, invalidate, notify))?;
        Ok(Self {
            #[cfg(target_os = "macos")]
            stream: None,
            thread: Some(thread),
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Stopping the stream drops its sender, which ends the thread's receive loop.
        #[cfg(target_os = "macos")]
        drop(self.stream.take());
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the file change bridge thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::paths::Mapping;

    fn config() -> BridgeConfig {
        BridgeConfig {
            max_batch: 4,
            ..BridgeConfig::new(ShareMap::new(
                vec![Mapping {
                    host: "/Users".into(),
                    guest: "/Users".into(),
                }],
                vec!["/Users/me/Library".into()],
            ))
        }
    }

    fn change(path: &str) -> Change {
        Change {
            path: path.into(),
            rescan: false,
        }
    }

    fn file(size: u64) -> FileState {
        FileState::Present {
            kind: 0o100_000,
            size,
            mtime_ns: 1,
        }
    }

    #[test]
    fn plans_map_filter_and_deduplicate() {
        let config = config();
        let mut debouncer = Debouncer::new();
        let changes = [
            change("/Users/me/app/b.js"),
            change("/Users/me/app/a.js"),
            change("/Users/me/app/a.js"),
            change("/Users/me/Library/Caches/x"),
            change("/private/tmp/y"),
        ];
        let plan_now =
            |debouncer: &mut Debouncer, size| plan(&changes, &config, debouncer, |_| file(size));
        assert_eq!(
            plan_now(&mut debouncer, 1),
            ["/Users/me/app/a.js", "/Users/me/app/b.js"]
        );
        // The echo of the guest's chmod: nothing changed.
        assert_eq!(plan_now(&mut debouncer, 1), Vec::<String>::new());
        // A real change.
        assert_eq!(plan_now(&mut debouncer, 2).len(), 2);
    }

    #[test]
    fn rescans_are_forwarded_even_without_a_change() {
        let config = config();
        let mut debouncer = Debouncer::new();
        let rescan = [Change {
            path: "/Users/me/app".into(),
            rescan: true,
        }];
        for _ in 0..2 {
            assert_eq!(
                plan(&rescan, &config, &mut debouncer, |_| FileState::Missing),
                ["/Users/me/app"]
            );
        }
    }

    #[test]
    fn large_plans_are_coalesced() {
        let config = config();
        let changes: Vec<Change> = (0..20)
            .map(|i| change(&format!("/Users/me/app/node_modules/p{}/f{i}.js", i % 2)))
            .collect();
        let plan = plan(&changes, &config, &mut Debouncer::new(), |_| file(1));
        assert_eq!(
            plan,
            [
                "/Users/me/app/node_modules/p0",
                "/Users/me/app/node_modules/p1"
            ]
        );
    }

    #[test]
    fn the_thread_notifies_and_stops_with_the_channel() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let notified = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&notified);
        let bridge = Bridge::from_channel(receiver, config(), move |paths| {
            calls.lock().expect("lock").push(paths);
            Err("guest is down".into())
        })
        .expect("start");
        // Paths that do not exist on this host: still forwarded once (missing is a state).
        sender
            .send(vec![change("/Users/hafen-test-missing/a")])
            .expect("send");
        sender
            .send(vec![change("/Users/hafen-test-missing/a")])
            .expect("send");
        drop(sender);
        drop(bridge);
        let notified = notified.lock().expect("lock");
        assert_eq!(*notified, [vec!["/Users/hafen-test-missing/a".to_owned()]]);
    }

    #[test]
    fn invalidation_sees_every_change_before_the_notification() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let events = Arc::new(Mutex::new(Vec::new()));
        let (seen, notified) = (Arc::clone(&events), Arc::clone(&events));
        let bridge = Bridge::from_channel_with(
            receiver,
            config(),
            move |changes| {
                let paths = changes.iter().map(|c| c.path.display().to_string());
                seen.lock()
                    .expect("lock")
                    .extend(paths.map(|p| format!("invalidate {p}")));
            },
            move |paths| {
                let paths = paths.into_iter().map(|p| format!("notify {p}"));
                notified.lock().expect("lock").extend(paths);
                Ok(())
            },
        )
        .expect("start");
        // The second batch is an echo (same state): no notification, but still invalidated;
        // excluded paths are invalidated too (the server decides what it caches).
        for _ in 0..2 {
            sender
                .send(vec![change("/Users/hafen-test-missing/b")])
                .expect("send");
        }
        sender
            .send(vec![change("/Users/me/Library/x")])
            .expect("send");
        drop(sender);
        drop(bridge);
        // Batches that wait are merged, so the exact interleaving depends on timing; the order
        // within a batch does not.
        let events = events.lock().expect("lock");
        let invalidated: Vec<_> = events
            .iter()
            .filter(|e| e.starts_with("invalidate"))
            .collect();
        assert_eq!(invalidated.len(), 3, "{events:?}");
        assert!(invalidated.contains(&&"invalidate /Users/me/Library/x".to_owned()));
        let notified: Vec<_> = events.iter().filter(|e| e.starts_with("notify")).collect();
        assert_eq!(
            notified,
            ["notify /Users/hafen-test-missing/b"],
            "{events:?}"
        );
        let first = |e: &str| events.iter().position(|x| x == e).expect("present");
        assert!(
            first("invalidate /Users/hafen-test-missing/b")
                < first("notify /Users/hafen-test-missing/b"),
            "{events:?}"
        );
    }
}
