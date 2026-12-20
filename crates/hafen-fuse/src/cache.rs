//! When the guest may keep a file's pages across opens (`FOPEN_KEEP_CACHE`), decided from the
//! host's data generation of the file, never from timestamps, events or delays (#79).
//! Experimental: only the `validated` profile uses it.
//!
//! The guest's page cache of an inode is filled by `READ` replies of this server and by the
//! guest's own writes. The server tracks, per inode (node id), which version of the host file
//! all cached pages are *proven* to come from, as a [`Stamp`]: the file's device and inode
//! number and its data generation. On macOS the generation is APFS's `ATTR_CMN_GEN_COUNT`, read
//! through the open descriptor (`hafen_fs::generation`), nonzero and unchanged exactly while
//! the file's data is unchanged. It is unknown (no stamp) while the file has a writable
//! mapping.
//!
//! An `OPEN` without `FOPEN_KEEP_CACHE` makes the guest drop the inode's pages before the
//! `open` call returns (`invalidate_inode_pages2` in `fuse_open`). When that has happened is
//! known to the server only by positive evidence: a `READ` *on that open's handle*, which the
//! guest can only send after the open returned. So:
//!
//! - An `OPEN` keeps the cache only if its descriptor's stamp equals the **confirmed** stamp.
//!   Otherwise the reply lacks `FOPEN_KEEP_CACHE`, nothing stays confirmed, and the open
//!   becomes **pending** with its stamp and handle.
//! - A `READ` whose `pread` was bracketed by two equal stamps equal to the pending one, on the
//!   pending handle, while no other reply since the pending open could have cached anything
//!   else, confirms the stamp. Reads on other handles never confirm (they may predate the
//!   drop); a read with any other or an unknown stamp, or a guest write, spoils the pending
//!   open, and removes a confirmed stamp. Until the next open, nothing is kept then.
//! - Every decision only ever withholds `FOPEN_KEEP_CACHE`. A concurrent second open that sees
//!   the same new stamp before the first open was confirmed does not keep either, so no
//!   `KEEP_CACHE` reply can reach the guest before the drop it depends on. A cancelled open
//!   never sends a read and never confirms; its `RELEASE` removes it.
//! - A read reply still in flight when an open's drop runs cannot survive it: the guest holds
//!   the page locked until the reply fills it, and the drop waits for the lock and then
//!   removes the page. A read the guest sends after the open returned reaches the host after
//!   the open's stamp was taken, so its own bracket catches any later change.
//! - Without a generation (Linux hosts, volumes without generation counts, a writable
//!   mapping) nothing is ever kept: the behavior of Apple's server.
//!
//! What it relies on: APFS changes the generation with every change of the data, such that a
//! `pread` bracketed by two equal nonzero generations returned the data of that generation,
//! and never gives a different file the same inode number and generation on one device.

use std::collections::HashMap;
use std::fs::File;
use std::num::NonZeroU64;
use std::sync::Mutex;

/// Source of a host file's data generation.
pub trait Generations: Send + Sync + std::fmt::Debug {
    /// The data generation of the open file, or `None` if it is unknown: the volume has none,
    /// the file has a writable mapping, or the call failed. `None` never keeps a cache.
    fn generation(&self, file: &File) -> Option<NonZeroU64>;
}

/// The version of a host file's data: device, inode number and data generation.
pub type Stamp = (u64, u64, NonZeroU64);

/// An open that did not keep the cache, waiting for a read on its own handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pending {
    stamp: Stamp,
    fh: u64,
    /// No reply since the open could have cached another version.
    clean: bool,
}

#[derive(Debug, Default)]
struct Entry {
    /// The version every cached page is proven to come from.
    confirmed: Option<Stamp>,
    pending: Option<Pending>,
}

/// What the server knows about the guest's cached pages, per inode (node id). Entries exist
/// only for inodes opened read-only under the validated profile.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    entries: Mutex<HashMap<u64, Entry>>,
}

impl Cache {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A read-only `OPEN` of `node` as handle `fh`, whose descriptor has `stamp`. Returns
    /// whether the reply may carry `FOPEN_KEEP_CACHE`.
    pub(crate) fn open(&self, node: u64, fh: u64, stamp: Option<Stamp>) -> bool {
        let mut entries = self.lock();
        let entry = entries.entry(node).or_default();
        if stamp.is_some() && entry.confirmed == stamp {
            return true;
        }
        entry.confirmed = None;
        entry.pending = stamp.map(|stamp| Pending {
            stamp,
            fh,
            clean: true,
        });
        false
    }

    /// A `READ` of `node` on handle `fh` whose `pread` was bracketed by `before` and `after`.
    pub(crate) fn read(&self, node: u64, fh: u64, before: Option<Stamp>, after: Option<Stamp>) {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(&node) else {
            return;
        };
        let seen = before.filter(|_| before == after);
        if entry.confirmed.is_some() && seen != entry.confirmed {
            entry.confirmed = None;
        }
        if let Some(pending) = &mut entry.pending {
            if seen != Some(pending.stamp) {
                pending.clean = false;
            } else if pending.fh == fh && pending.clean {
                entry.confirmed = Some(pending.stamp);
                entry.pending = None;
            }
        }
    }

    /// The guest changes the file's data or size, or opened it writable.
    pub(crate) fn written(&self, node: u64) {
        if let Some(entry) = self.lock().get_mut(&node) {
            *entry = Entry::default();
        }
    }

    /// The guest released handle `fh` of `node`.
    pub(crate) fn release(&self, node: u64, fh: u64) {
        if let Some(entry) = self.lock().get_mut(&node)
            && entry.pending.is_some_and(|p| p.fh == fh)
        {
            entry.pending = None;
        }
    }

    /// The guest forgot `node`: drop what is known. Node ids are never reused.
    pub(crate) fn forget(&self, node: u64) {
        self.lock().remove(&node);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the cache takes stamps as `Option`; keeps the tests short"
    )]
    fn stamp(ino: u64, generation: u64) -> Option<Stamp> {
        Some((1, ino, NonZeroU64::new(generation).expect("nonzero")))
    }

    /// Opens `node` as `fh` with `s`, reads on that handle, and reports whether the open kept.
    fn open_and_read(cache: &Cache, node: u64, fh: u64, s: Option<Stamp>) -> bool {
        let kept = cache.open(node, fh, s);
        cache.read(node, fh, s, s);
        kept
    }

    #[test]
    fn keeps_only_a_confirmed_unchanged_version() {
        let cache = Cache::default();
        assert!(
            !open_and_read(&cache, 7, 1, stamp(10, 5)),
            "nothing cached yet"
        );
        assert!(
            cache.open(7, 2, stamp(10, 5)),
            "same object, same generation"
        );
        assert!(cache.open(7, 3, stamp(10, 5)), "still the same");
        // Changed data: a new generation drops the pages.
        assert!(!open_and_read(&cache, 7, 4, stamp(10, 6)));
        assert!(cache.open(7, 5, stamp(10, 6)));
        // Replaced: another inode number with an equal generation is another object.
        assert!(!cache.open(7, 6, stamp(11, 6)));
    }

    #[test]
    fn only_a_read_on_the_pending_handle_confirms() {
        let cache = Cache::default();
        assert!(!cache.open(1, 10, stamp(2, 3)));
        // A concurrent open with the same new stamp before any read on handle 10: its reply
        // could reach the guest before handle 10's drop, so it must not keep.
        assert!(!cache.open(1, 11, stamp(2, 3)));
        // Reads on an older or a parallel handle never confirm.
        cache.read(1, 10, stamp(2, 3), stamp(2, 3));
        cache.read(1, 9, stamp(2, 3), stamp(2, 3));
        assert!(
            !cache.open(1, 12, stamp(2, 3)),
            "only handle 11 can confirm, then 12"
        );
        cache.read(1, 12, stamp(2, 3), stamp(2, 3));
        assert!(cache.open(1, 13, stamp(2, 3)));
    }

    #[test]
    fn an_open_that_never_reads_never_confirms() {
        let cache = Cache::default();
        assert!(!cache.open(1, 10, stamp(2, 3)));
        cache.release(1, 10); // cancelled or closed unread
        cache.read(1, 10, stamp(2, 3), stamp(2, 3));
        assert!(!cache.open(1, 11, stamp(2, 3)));
    }

    #[test]
    fn reordered_opens_of_two_versions_keep_nothing() {
        let cache = Cache::default();
        assert!(!open_and_read(&cache, 1, 1, stamp(2, 3)));
        // Open A took stamp 3, open B stamp 4 later, but the cache sees B first.
        assert!(!cache.open(1, 11, stamp(2, 4)));
        assert!(!cache.open(1, 10, stamp(2, 3)), "A: confirmed was cleared");
        // Reads on B see 4, the pending open is A's: no confirmation, and spoiled.
        cache.read(1, 11, stamp(2, 4), stamp(2, 4));
        cache.read(1, 10, stamp(2, 4), stamp(2, 4));
        assert!(!cache.open(1, 12, stamp(2, 4)));
        assert!(!cache.open(1, 13, stamp(2, 3)));
    }

    #[test]
    fn a_stale_read_on_an_older_handle_spoils_the_pending_open() {
        let cache = Cache::default();
        assert!(!open_and_read(&cache, 1, 1, stamp(2, 3)));
        assert!(!cache.open(1, 2, stamp(2, 4)), "host changed");
        cache.read(1, 1, stamp(2, 3), stamp(2, 3)); // impossible on APFS, but never trusted
        cache.read(1, 2, stamp(2, 4), stamp(2, 4));
        assert!(
            !cache.open(1, 3, stamp(2, 4)),
            "spoiled until the next open"
        );
        cache.read(1, 3, stamp(2, 4), stamp(2, 4));
        assert!(cache.open(1, 4, stamp(2, 4)));
    }

    #[test]
    fn unknown_generations_never_keep() {
        let cache = Cache::default();
        assert!(!open_and_read(&cache, 1, 1, None));
        assert!(!cache.open(1, 2, None));
        assert!(!open_and_read(&cache, 1, 3, stamp(2, 3)));
        assert!(!cache.open(1, 4, None), "mapped writable on the host");
        assert!(
            !cache.open(1, 5, stamp(2, 3)),
            "the pages were dropped by the last open"
        );
    }

    #[test]
    fn a_read_that_saw_a_change_drops_the_confirmation() {
        for (before, after) in [
            (stamp(2, 3), stamp(2, 4)), // a write overlapped the pread
            (stamp(2, 4), stamp(2, 4)), // the file changed after the open
            (stamp(2, 3), None),        // mapped writable during the pread
            (None, stamp(2, 3)),
            (stamp(9, 3), stamp(9, 3)), // replaced
        ] {
            let cache = Cache::default();
            assert!(!open_and_read(&cache, 1, 1, stamp(2, 3)));
            cache.read(1, 1, before, after);
            assert!(
                !cache.open(1, 2, stamp(2, 3)),
                "{before:?} → {after:?} must drop the pages"
            );
            cache.read(1, 2, stamp(2, 3), stamp(2, 3));
            assert!(
                cache.open(1, 3, stamp(2, 3)),
                "confirmed again after the drop"
            );
        }
    }

    #[test]
    fn guest_writes_and_forgets_drop_everything() {
        let cache = Cache::default();
        assert!(!open_and_read(&cache, 1, 1, stamp(2, 3)));
        cache.written(1);
        assert!(!open_and_read(&cache, 1, 2, stamp(2, 3)));
        // A write while an open is pending spoils it too.
        assert!(cache.open(1, 3, stamp(2, 3)));
        assert!(!cache.open(1, 4, stamp(2, 4)));
        cache.written(1);
        cache.read(1, 4, stamp(2, 4), stamp(2, 4));
        assert!(!cache.open(1, 5, stamp(2, 4)));
        cache.forget(1);
        assert_eq!(cache.len(), 0);
        assert!(!cache.open(1, 6, stamp(2, 4)));
    }

    #[test]
    fn writes_reads_and_releases_create_no_entries() {
        let cache = Cache::default();
        cache.written(1);
        cache.read(1, 1, stamp(2, 3), stamp(2, 3));
        cache.release(1, 1);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn inodes_are_independent() {
        let cache = Cache::default();
        assert!(!open_and_read(&cache, 1, 1, stamp(2, 3)));
        assert!(!cache.open(4, 2, stamp(5, 6)));
        cache.read(4, 2, stamp(5, 7), stamp(5, 7));
        assert!(cache.open(1, 3, stamp(2, 3)));
        assert!(!cache.open(4, 4, stamp(5, 6)));
    }
}
