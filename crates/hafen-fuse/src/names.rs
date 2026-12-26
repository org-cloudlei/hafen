//! Names the guest's relay answers itself, without a round trip to the host (#43).
//! Experimental: only with [`Profile::relay_names`](crate::Profile::relay_names), and only
//! after the host granted it ([`crate::abi::HAFEN_NAMES`]).
//!
//! Two kinds of `LOOKUP` are forced by the guest kernel whatever the timeouts, and were most
//! of what a new file still cost in the `lean` profile (`bench/fs.md`):
//!
//! - **The revalidation of a directory.** `mkdir` of an existing directory (npm's tar calls
//!   it for the parent of every file) makes the kernel look the name up again although its
//!   entry is still valid (`LOOKUP_EXCL`). The relay answers from the entry the host sent for
//!   that name, for as long as the host said the entry is valid, counted from when the
//!   request went to the host, and only while it holds the directory's current attributes
//!   (below). The answer carries the time that is left of each, so the guest never trusts
//!   either longer than the host allowed.
//! - **The miss before a new file.** Every `open(O_CREAT)` of a name the kernel has not seen
//!   starts with a `LOOKUP`. In a directory the guest created through this mount less than a
//!   negative timeout ago, every name the guest did not create there itself is missing: the
//!   host made the directory empty at that time. The relay answers such a miss with a negative
//!   entry valid until that time has passed.
//!
//! Both answers say what the kernel's own cache would say under the same timeouts: what the
//! host verified at most one timeout ago. Nothing is answered from older knowledge, and only
//! `LOOKUP` is answered: `CREATE`, `MKDIR`, `RENAME` and every other request still go to the
//! host, which decides about the file system as it is.
//!
//! ## Attributes
//!
//! A `LOOKUP` reply replaces the attributes the kernel holds, so an answer from here must
//! carry the directory's attributes as they are now, including the change of its times by the
//! file the guest created in it a moment ago. The relay holds them only as **proven current**:
//!
//! - After each request that changed a directory, the host sends the directory's attributes
//!   in front of the reply ([`crate::abi::HAFEN_ATTR`]). It reads them while it holds the
//!   stream for writing, so they are newer than every reply written before.
//! - The relay counts the requests on their way that may change a directory's attributes
//!   (anything but plain reads of it). Attributes from the host count as current only if no
//!   such request other than the one they belong to is on its way; any such request sent
//!   later makes them unknown again. The attributes in an entry from the host (`LOOKUP`,
//!   `MKDIR`) count only if no such request was on its way since the entry's request went out.
//! - Without current attributes the request goes to the host, as before.
//!
//! The relay never answers with something older than what the kernel already got from the
//! host: a `GETATTR` reply for a directory replaces the relay's attributes of it (or makes
//! them unknown), every `LOOKUP` reply replaces what is known for its name, and a
//! `READDIRPLUS` of a directory, which hands the kernel its children afresh, ends the answers
//! for everything learned in that directory before.
//!
//! ## What is dropped, and when
//!
//! - a name the guest removes or renames (and both names of a rename): when the request
//!   passes and again when its reply passes, so no reply still in flight brings it back;
//! - everything, when the host answers `ESTALE`: the guest then looks every component up again
//!   and must reach the host;
//! - the host's invalidations (`FSEvents`): an entry by its name, a directory's attributes;
//!   a directory that got a new name stops being answered for, and the misses the relay
//!   answered in it are invalidated in the guest kernel too, in front of the host's
//!   notification (the host does not know them);
//! - a node the kernel forgets.
//!
//! Each positive answer gives the kernel one more reference to the node that the host has not
//! counted. The relay subtracts them from the `FORGET` it forwards, so the host's count
//! reaches zero exactly when the kernel's does.
//!
//! This module is the bookkeeping only (no I/O): [`crate::relay`] calls it with every message
//! in each direction.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::abi::{self, InHeader, Op, Request, opcode};

/// `ESTALE` on Linux, as the kernel sees it in a reply.
const ESTALE: i32 = 116;

/// Size of a `fuse_entry_out` (protocol 7.9 and later) and where its `fuse_attr` starts.
const ENTRY_LEN: usize = 128;
const ENTRY_ATTR: usize = 40;

/// Shortest validity worth answering with: below it the entry counts as expired.
const MIN_LEFT: Duration = Duration::from_millis(1);

/// Directory entries remembered at most; expired ones go first, then all.
const MAX_DIRS: usize = 65_536;
/// Directories the guest just created that are remembered at most.
const MAX_FRESH: usize = 4096;
/// Misses answered per new directory; then the directory is no longer answered for.
const MAX_DENIED: usize = 4096;
/// Requests on their way to the host that are remembered at most. The kernel never has that
/// many; beyond it the relay stops answering for good.
const MAX_PENDING: usize = 65_536;
/// Nodes whose changes are counted at most; idle ones are dropped beyond it.
const MAX_CHANGED: usize = 16_384;

type Name = Box<[u8]>;
type Key = (u64, Name);

/// What the relay answered itself, for logs and benchmarks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Lookups of a known directory.
    pub directories: u64,
    /// Misses in a directory the guest just created.
    pub misses: u64,
    /// Entries of the guest kernel invalidated because the host reported a change in such a
    /// directory.
    pub invalidated: u64,
}

/// A directory entry as the host sent it.
#[derive(Debug, Clone)]
struct Dir {
    node: u64,
    /// The `fuse_entry_out` of the host's reply, with the newest attributes.
    entry: [u8; ENTRY_LEN],
    /// Until when the host's reply allows trusting the name.
    expires: Instant,
    /// Until when the attributes may be trusted; `None` while they are not proven current.
    attributes: Option<Instant>,
    /// The clock when the host's reply came: answered only if its parent was not listed since.
    learned: u64,
}

/// A directory the guest created through this mount.
#[derive(Debug)]
struct Fresh {
    /// Until when names the guest did not create in it are known to be missing.
    until: Instant,
    /// Names the guest created in it (or tried to): always the host's to answer.
    made: HashSet<Name>,
    /// Misses answered here, which the guest kernel may still hold.
    denied: Vec<Name>,
}

/// Requests that may change a node's attributes.
#[derive(Debug)]
struct Changes {
    /// On their way to the host.
    on_the_way: u32,
    /// The clock when the last one went out or was answered.
    last: u64,
    /// When the last one went out.
    sent: Instant,
}

/// A `LOOKUP` or `MKDIR` on its way to the host.
#[derive(Debug)]
struct Asked {
    key: Key,
    /// A `MKDIR`: the directory is new.
    made: bool,
    epoch: u64,
    clock: u64,
    sent: Instant,
}

/// A `GETATTR` of a known directory on its way to the host.
#[derive(Debug)]
struct Read {
    node: u64,
    clock: u64,
    sent: Instant,
}

/// A request on its way to the host whose reply matters here.
#[derive(Debug, Default)]
struct Pending {
    entry: Option<Asked>,
    attributes: Option<Read>,
    /// A `READDIRPLUS` of this directory (0: none).
    listed: u64,
    /// Names an `UNLINK`, `RMDIR` or `RENAME` removes.
    removed: Vec<Key>,
    /// Nodes whose attributes it may change (0: none).
    changes: [u64; 2],
}

#[derive(Debug, Default)]
struct State {
    /// Cleared for good if the bookkeeping overflows: every lookup goes to the host then.
    /// References handed out before are still subtracted.
    answering: bool,
    /// How long a new directory's misses are answered; zero: never.
    negative: Duration,
    /// Raised whenever a name is dropped; a reply to a request sent before is not remembered.
    epoch: u64,
    /// Counts the requests that may change attributes, out and back.
    clock: u64,
    /// Changes of nodes without an entry in `changed` were last possible at this clock.
    floor: u64,
    pending: HashMap<u64, Pending>,
    dirs: HashMap<Key, Dir>,
    /// The names in `dirs` per node.
    by_node: HashMap<u64, Vec<Key>>,
    fresh: HashMap<u64, Fresh>,
    changed: HashMap<u64, Changes>,
    /// The clock when a directory's children were last handed to the kernel afresh
    /// (`READDIRPLUS`), and the same for directories without an entry here.
    listed: HashMap<u64, u64>,
    listed_floor: u64,
    /// References the kernel got from answers here, per node.
    grants: HashMap<u64, u64>,
    counts: Counts,
}

/// The relay's bookkeeping of names; see the module documentation.
#[derive(Debug, Default)]
pub struct Names {
    enabled: AtomicBool,
    state: Mutex<State>,
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn name_of(name: &std::ffi::OsStr) -> Name {
    use std::os::unix::ffi::OsStrExt as _;
    name.as_bytes().into()
}

/// `FUSE_NOTIFY_INVAL_ENTRY` for `name` in `parent`.
fn inval_entry(parent: u64, name: &[u8]) -> Vec<u8> {
    let mut out = abi::Out::with_capacity(16 + name.len() + 1);
    out.u64(parent)
        .u32(u32::try_from(name.len()).unwrap_or(0))
        .u32(0)
        .raw(name)
        .raw(&[0]);
    abi::notification(abi::notify::INVAL_ENTRY, &out.bytes)
}

/// The validity in a reply: seconds and nanoseconds, bounded.
fn validity(secs: u64, nanos: u32) -> Duration {
    Duration::new(secs.min(3600), nanos.min(999_999_999))
}

impl State {
    fn forget_key(&mut self, key: &Key) {
        if let Some(dir) = self.dirs.remove(key)
            && let Some(keys) = self.by_node.get_mut(&dir.node)
        {
            keys.retain(|k| k != key);
            if keys.is_empty() {
                self.by_node.remove(&dir.node);
            }
        }
    }

    fn remember_dir(&mut self, key: Key, dir: Dir, now: Instant) {
        self.forget_key(&key);
        if self.dirs.len() >= MAX_DIRS {
            self.dirs.retain(|_, dir| dir.expires > now);
            if self.dirs.len() >= MAX_DIRS {
                self.dirs.clear();
            }
            let dirs = &self.dirs;
            self.by_node.retain(|_, keys| {
                keys.retain(|key| dirs.contains_key(key));
                !keys.is_empty()
            });
        }
        self.by_node.entry(dir.node).or_default().push(key.clone());
        self.dirs.insert(key, dir);
    }

    fn remember_fresh(&mut self, node: u64, until: Instant, now: Instant) {
        if self.fresh.len() >= MAX_FRESH {
            // Past `until` the kernel's negative entries have expired with it.
            self.fresh.retain(|_, fresh| fresh.until > now);
            if self.fresh.len() >= MAX_FRESH {
                return;
            }
        }
        self.fresh.insert(
            node,
            Fresh {
                until,
                made: HashSet::new(),
                denied: Vec::new(),
            },
        );
    }

    /// The guest creates `name` in `parent`: from now on the host answers for it.
    fn made(&mut self, parent: u64, name: &std::ffi::OsStr) {
        if let Some(fresh) = self.fresh.get_mut(&parent) {
            fresh.made.insert(name_of(name));
        }
    }

    /// `parent` is no longer answered for. Returns the invalidations for the misses answered
    /// in it that the kernel may still hold.
    fn stale_fresh(&mut self, parent: u64, now: Instant) -> Vec<Vec<u8>> {
        let Some(fresh) = self.fresh.remove(&parent) else {
            return Vec::new();
        };
        if fresh.until <= now {
            return Vec::new();
        }
        self.counts.invalidated += fresh.denied.len() as u64;
        fresh
            .denied
            .iter()
            .map(|name| inval_entry(parent, name))
            .collect()
    }

    /// The attributes held for `node` are no longer proven current.
    fn unknown_attributes(&mut self, node: u64) {
        if let Some(keys) = self.by_node.get(&node) {
            for key in keys {
                if let Some(dir) = self.dirs.get_mut(key) {
                    dir.attributes = None;
                }
            }
        }
    }

    /// A request that may change the attributes of `node` goes to the host.
    fn changing(&mut self, node: u64, now: Instant) {
        self.clock += 1;
        if self.changed.len() >= MAX_CHANGED && !self.changed.contains_key(&node) {
            self.changed.retain(|_, changes| changes.on_the_way > 0);
            self.floor = self.clock;
        }
        let clock = self.clock;
        let changes = self.changed.entry(node).or_insert(Changes {
            on_the_way: 0,
            last: clock,
            sent: now,
        });
        changes.on_the_way += 1;
        changes.last = clock;
        changes.sent = now;
        self.unknown_attributes(node);
    }

    /// The host answered a request that may have changed the attributes of `node`.
    fn changed(&mut self, node: u64) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(changes) = self.changed.get_mut(&node) {
            changes.on_the_way = changes.on_the_way.saturating_sub(1);
            changes.last = clock;
        }
    }

    /// Whether attributes of `node` that the host read after `clock` are current: no request
    /// that may change them was on its way then or since.
    fn unchanged_since(&self, node: u64, clock: u64) -> bool {
        clock >= self.floor
            && self
                .changed
                .get(&node)
                .is_none_or(|changes| changes.on_the_way == 0 && changes.last <= clock)
    }

    /// The kernel gets the children of `parent` afresh, or just got them.
    fn listing(&mut self, parent: u64) {
        self.clock += 1;
        if self.listed.len() >= MAX_CHANGED && !self.listed.contains_key(&parent) {
            self.listed.clear();
            self.listed_floor = self.clock;
        }
        self.listed.insert(parent, self.clock);
    }

    fn clear(&mut self) {
        self.epoch += 1;
        self.dirs.clear();
        self.by_node.clear();
        self.fresh.clear();
    }

    fn pending(&mut self, unique: u64) -> Option<&mut Pending> {
        if self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&unique) {
            // Not reached by a kernel; whatever sends this, answer nothing from now on.
            self.answering = false;
            self.pending.clear();
            self.changed.clear();
            self.clear();
            return None;
        }
        Some(self.pending.entry(unique).or_default())
    }

    /// The kernel forgets `count` references of `node`. Returns how many the host counted.
    fn forgotten(&mut self, node: u64, count: u64) -> u64 {
        if let Some(keys) = self.by_node.remove(&node) {
            for key in keys {
                self.dirs.remove(&key);
            }
        }
        self.fresh.remove(&node);
        let Some(granted) = self.grants.get_mut(&node) else {
            return count;
        };
        let here = count.min(*granted);
        *granted -= here;
        if *granted == 0 {
            self.grants.remove(&node);
        }
        count - here
    }

    fn lookup(
        &mut self,
        unique: u64,
        parent: u64,
        name: &std::ffi::OsStr,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let key = (parent, name_of(name));
        let listed = self
            .listed
            .get(&parent)
            .copied()
            .unwrap_or(0)
            .max(self.listed_floor);
        if let Some(dir) = self.dirs.get(&key) {
            let left = dir
                .expires
                .checked_duration_since(now)
                .filter(|left| *left >= MIN_LEFT && dir.learned > listed);
            let attributes = dir
                .attributes
                .and_then(|until| until.checked_duration_since(now))
                .filter(|left| *left >= MIN_LEFT);
            match (left, attributes) {
                (Some(left), Some(attributes)) => {
                    let mut entry = dir.entry;
                    // entry_valid, attr_valid, entry_valid_nsec, attr_valid_nsec.
                    entry[16..24].copy_from_slice(&left.as_secs().to_ne_bytes());
                    entry[24..32].copy_from_slice(&attributes.as_secs().to_ne_bytes());
                    entry[32..36].copy_from_slice(&left.subsec_nanos().to_ne_bytes());
                    entry[36..40].copy_from_slice(&attributes.subsec_nanos().to_ne_bytes());
                    *self.grants.entry(dir.node).or_default() += 1;
                    self.counts.directories += 1;
                    return Some(abi::reply(unique, 0, &entry));
                }
                // The host's reply brings current attributes.
                (Some(_), None) => {}
                (None, _) => self.forget_key(&key),
            }
        }
        if let Some(fresh) = self.fresh.get_mut(&parent) {
            match fresh.until.checked_duration_since(now) {
                Some(left)
                    if left >= MIN_LEFT
                        && fresh.denied.len() < MAX_DENIED
                        && !fresh.made.contains(&key.1) =>
                {
                    fresh.denied.push(key.1);
                    self.counts.misses += 1;
                    let mut out = abi::Out::with_capacity(ENTRY_LEN);
                    abi::entry_out(&mut out, 0, 0, left, Duration::ZERO, &abi::Attr::default());
                    return Some(abi::reply(unique, 0, &out.bytes));
                }
                Some(_) => {}
                None => {
                    self.fresh.remove(&parent);
                }
            }
        }
        let (epoch, clock) = (self.epoch, self.clock);
        if let Some(pending) = self.pending(unique) {
            pending.entry = Some(Asked {
                key,
                made: false,
                epoch,
                clock,
                sent: now,
            });
        }
        None
    }

    /// The host's entry for a `LOOKUP` or `MKDIR` that `asked`.
    fn entry(&mut self, asked: Asked, body: &[u8], now: Instant) {
        // Whatever the host says now replaces what was known for the name.
        self.forget_key(&asked.key);
        if asked.epoch != self.epoch || body.len() < ENTRY_LEN {
            return;
        }
        let (Some(node), Some(secs), Some(attr_secs), Some(nanos), Some(attr_nanos), Some(mode)) = (
            u64_at(body, 0),
            u64_at(body, 16),
            u64_at(body, 24),
            u32_at(body, 32),
            u32_at(body, 36),
            u32_at(body, 100),
        ) else {
            return;
        };
        // Only directories: a file's entry is never asked for again while it is valid.
        if node == 0 || mode & 0o170_000 != 0o040_000 {
            return;
        }
        let expires = asked.sent + validity(secs, nanos);
        if expires <= now {
            return;
        }
        let attributes = Some(asked.sent + validity(attr_secs, attr_nanos))
            .filter(|until| *until > now && self.unchanged_since(node, asked.clock));
        let mut entry = [0; ENTRY_LEN];
        entry.copy_from_slice(&body[..ENTRY_LEN]);
        self.clock += 1;
        let dir = Dir {
            node,
            entry,
            expires,
            attributes,
            learned: self.clock,
        };
        self.remember_dir(asked.key, dir, now);
        if asked.made && !self.negative.is_zero() {
            // Empty when the host created it, which was after the request went out.
            let until = asked.sent + self.negative;
            self.remember_fresh(node, until, now);
        }
    }

    /// The host's reply to a `GETATTR` of a known directory (`fuse_attr_out`; empty: none).
    fn read(&mut self, read: &Read, body: &[u8], now: Instant) {
        // The kernel has these now; what was held before may be older.
        self.unknown_attributes(read.node);
        let (Some(secs), Some(nanos), Some(attr)) =
            (u64_at(body, 0), u32_at(body, 8), body.get(16..16 + 88))
        else {
            return;
        };
        let until = read.sent + validity(secs, nanos);
        if until <= now
            || !self.unchanged_since(read.node, read.clock)
            || u32_at(attr, 60).is_none_or(|mode| mode & 0o170_000 != 0o040_000)
        {
            return;
        }
        if let Some(keys) = self.by_node.get(&read.node) {
            for key in keys {
                if let Some(dir) = self.dirs.get_mut(key) {
                    dir.entry[ENTRY_ATTR..].copy_from_slice(attr);
                    dir.attributes = Some(until);
                }
            }
        }
    }

    /// The nodes whose attributes `request` may change, and its bookkeeping by name.
    #[allow(clippy::too_many_lines, reason = "one arm per opcode")]
    fn passing(
        &mut self,
        header: &InHeader,
        request: &Request<'_>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let node = header.nodeid;
        let unique = header.unique;
        let mut changes = [0; 2];
        let mut asked = None;
        let mut removed = Vec::new();
        let mut listed = 0;
        match &request.op {
            Op::Lookup { name } => {
                if self.answering {
                    return self.lookup(unique, node, name, now);
                }
                return None;
            }
            Op::GetAttr { .. } => {
                // The kernel gets the attributes the host has now: so does the relay.
                if self.by_node.contains_key(&node) {
                    let (clock, sent) = (self.clock, now);
                    if let Some(pending) = self.pending(unique) {
                        pending.attributes = Some(Read { node, clock, sent });
                    }
                }
                return None;
            }
            Op::Mkdir { name, .. } => {
                self.made(node, name);
                self.forget_key(&(node, name_of(name)));
                asked = Some(Asked {
                    key: (node, name_of(name)),
                    made: true,
                    epoch: self.epoch,
                    clock: self.clock,
                    sent: now,
                });
                changes[0] = node;
            }
            Op::Create { name, .. }
            | Op::Mknod { name, .. }
            | Op::Symlink { name, .. }
            | Op::Link { name, .. } => {
                self.made(node, name);
                // If this succeeds, no directory has the name.
                self.forget_key(&(node, name_of(name)));
                changes[0] = node;
            }
            Op::Unlink { name } | Op::Rmdir { name } => {
                removed.push((node, name_of(name)));
                changes[0] = node;
            }
            Op::Rename {
                newdir, old, new, ..
            } => {
                self.made(*newdir, new);
                // An exchange puts a name into the old directory too.
                self.made(node, old);
                removed.push((node, name_of(old)));
                removed.push((*newdir, name_of(new)));
                changes = [node, if *newdir == node { 0 } else { *newdir }];
            }
            // Requests that leave the attributes of their node alone and add no name to it.
            Op::OpenDir
            | Op::ReleaseDir { .. }
            | Op::FsyncDir { .. }
            | Op::StatFs
            | Op::GetXattr { .. }
            | Op::ListXattr { .. }
            | Op::Access { .. }
            | Op::Interrupt
            | Op::Init { .. }
            | Op::Destroy
            | Op::ReadLink
            | Op::Open { .. }
            | Op::Read { .. }
            | Op::Write { .. }
            | Op::Release { .. }
            | Op::Fsync { .. }
            | Op::Flush { .. }
            | Op::Lseek { .. }
            | Op::Forget { .. }
            | Op::BatchForget { .. } => return None,
            // Changes of the node's own attributes (a directory's access time by `READDIR`).
            Op::ReadDir { plus, .. } => {
                if *plus {
                    self.listing(node);
                    listed = node;
                }
                changes[0] = node;
            }
            Op::SetAttr(_)
            | Op::SetXattr { .. }
            | Op::RemoveXattr { .. }
            | Op::Fallocate { .. } => changes[0] = node,
            // Anything else (`TMPFILE`, a request this code does not know): the host answers
            // for the directory from now on.
            Op::Unsupported => {
                if header.opcode == opcode::STATX {
                    return None;
                }
                self.fresh.remove(&node);
                changes[0] = node;
            }
        }
        if !removed.is_empty() {
            self.epoch += 1;
            for key in &removed {
                self.forget_key(key);
            }
        }
        for node in changes {
            if node != 0 {
                self.changing(node, now);
            }
        }
        if let Some(pending) = self.pending(unique) {
            *pending = Pending {
                entry: asked,
                attributes: None,
                listed,
                removed,
                changes,
            };
        }
        None
    }
}

impl Names {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the host granted answering names. Until then every method does nothing, and
    /// the relay need not call them.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// The host's grant: `negative` is how long the misses of a new directory are answered
    /// (zero: never). Directory entries are answered for as long as each reply says.
    pub fn grant(&self, negative: Duration) {
        let mut state = self.lock();
        state.negative = negative;
        state.answering = true;
        self.enabled.store(true, Ordering::SeqCst);
    }

    /// What was answered here so far.
    #[must_use]
    pub fn counts(&self) -> Counts {
        self.lock().counts
    }

    /// A request from the kernel, before it goes to the host. `Some` is the reply to write to
    /// the kernel instead of forwarding the request. The counts of a `FORGET` are reduced in
    /// place by the references the relay handed out itself.
    pub fn request(&self, message: &mut [u8], now: Instant) -> Option<Vec<u8>> {
        let header = InHeader::parse(message).ok()?;
        // Reading and writing files: nothing to do, and no lock.
        if matches!(
            header.opcode,
            opcode::READ | opcode::WRITE | opcode::RELEASE | opcode::OPEN
        ) {
            return None;
        }
        let mut state = self.lock();
        if header.opcode == opcode::FORGET {
            let count = u64_at(message, abi::IN_HEADER_LEN)?;
            let left = state.forgotten(header.nodeid, count);
            message[abi::IN_HEADER_LEN..abi::IN_HEADER_LEN + 8]
                .copy_from_slice(&left.to_ne_bytes());
            return None;
        }
        if header.opcode == opcode::BATCH_FORGET {
            // `fuse_batch_forget_in` (count, dummy), then `count` times (nodeid, nlookup).
            let count = u32_at(message, abi::IN_HEADER_LEN)? as usize;
            for index in 0..count {
                let at = abi::IN_HEADER_LEN + 8 + index * 16;
                let (Some(node), Some(n)) = (u64_at(message, at), u64_at(message, at + 8)) else {
                    break;
                };
                let left = state.forgotten(node, n);
                message[at + 8..at + 16].copy_from_slice(&left.to_ne_bytes());
            }
            return None;
        }
        let Ok(request) = Request::parse(message) else {
            // Not understood: whatever it does to this node, the host answers for it.
            let node = header.nodeid;
            state.fresh.remove(&node);
            state.changing(node, now);
            if let Some(pending) = state.pending(header.unique) {
                pending.changes = [node, 0];
            }
            return None;
        };
        state.passing(&header, &request, now)
    }

    /// A reply from the host, before it is written to the kernel.
    pub fn reply(&self, message: &[u8], now: Instant) {
        let (Some(error), Some(unique)) = (u32_at(message, 4), u64_at(message, 8)) else {
            return;
        };
        let error = i32::from_ne_bytes(error.to_ne_bytes());
        let mut state = self.lock();
        if error == -ESTALE {
            // The guest looks the whole path up again and must reach the host with it.
            state.clear();
        }
        let Some(pending) = state.pending.remove(&unique) else {
            return;
        };
        for node in pending.changes {
            if node != 0 {
                state.changed(node);
            }
        }
        if !pending.removed.is_empty() {
            // Again: a lookup answered before the removal took effect may have passed.
            state.epoch += 1;
            for key in &pending.removed {
                state.forget_key(key);
            }
        }
        if pending.listed != 0 {
            state.listing(pending.listed);
        }
        let body = &message[abi::OUT_HEADER_LEN.min(message.len())..];
        if let Some(read) = pending.attributes {
            state.read(&read, if error == 0 { body } else { &[] }, now);
        }
        if let Some(asked) = pending.entry {
            state.entry(asked, if error == 0 { body } else { &[] }, now);
        }
    }

    /// The host's attributes of directory `node` ([`abi::HAFEN_ATTR`]), read after the request
    /// whose reply follows changed it: `attr` is the `fuse_attr`, trusted for `valid`.
    pub fn attributes(&self, node: u64, valid: Duration, attr: &[u8], now: Instant) {
        let mut state = self.lock();
        // Current only if the request they belong to is the only one on its way that may
        // change them; counted from when that request went out.
        let Some(until) = state
            .changed
            .get(&node)
            .filter(|changes| changes.on_the_way == 1)
            .map(|changes| changes.sent + valid)
            .filter(|until| *until > now)
        else {
            return;
        };
        let Some(keys) = state.by_node.get(&node).cloned() else {
            return;
        };
        for key in keys {
            if let Some(dir) = state.dirs.get_mut(&key)
                && attr.len() == ENTRY_LEN - ENTRY_ATTR
            {
                dir.entry[ENTRY_ATTR..].copy_from_slice(attr);
                dir.attributes = Some(until);
            }
        }
    }

    /// A notification from the host, before it is written to the kernel. Returns
    /// notifications to write in front of it: the invalidations of misses answered here that
    /// the host's notification makes doubtful.
    pub fn notification(&self, message: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let Some(code) = u32_at(message, 4) else {
            return Vec::new();
        };
        let code = i32::from_ne_bytes(code.to_ne_bytes());
        let body = &message[abi::OUT_HEADER_LEN.min(message.len())..];
        let mut state = self.lock();
        match code {
            abi::notify::INVAL_INODE => match u64_at(body, 0) {
                // The directory's attributes or listing changed on the host. Its own entry
                // is still right.
                Some(node) => {
                    state.unknown_attributes(node);
                    state.stale_fresh(node, now)
                }
                None => Vec::new(),
            },
            abi::notify::INVAL_ENTRY => {
                let (Some(parent), Some(len)) = (u64_at(body, 0), u32_at(body, 8)) else {
                    state.clear();
                    return Vec::new();
                };
                state.epoch += 1;
                if let Some(name) = body.get(16..16 + len as usize) {
                    state.forget_key(&(parent, name.into()));
                }
                state.unknown_attributes(parent);
                state.stale_fresh(parent, now)
            }
            _ => {
                // Not sent by this host today: assume it changes anything.
                let parents: Vec<u64> = state.fresh.keys().copied().collect();
                let extra = parents
                    .into_iter()
                    .flat_map(|parent| state.stale_fresh(parent, now))
                    .collect();
                state.clear();
                extra
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::Attr;

    const SECOND: Duration = Duration::from_secs(1);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn request(opcode: u32, unique: u64, node: u64, body: &[u8]) -> Vec<u8> {
        let len = abi::IN_HEADER_LEN + body.len();
        let mut out = abi::Out::with_capacity(len);
        out.u32(u32::try_from(len).unwrap())
            .u32(opcode)
            .u64(unique)
            .u64(node)
            .u32(0)
            .u32(0)
            .u32(0)
            .u16(0)
            .u16(0)
            .raw(body);
        out.bytes
    }

    fn named(name: &str) -> Vec<u8> {
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }

    fn lookup(unique: u64, parent: u64, name: &str) -> Vec<u8> {
        request(opcode::LOOKUP, unique, parent, &named(name))
    }

    fn mkdir(unique: u64, parent: u64, name: &str) -> Vec<u8> {
        let mut body = vec![0; 8];
        body.extend(named(name));
        request(opcode::MKDIR, unique, parent, &body)
    }

    fn create(unique: u64, parent: u64, name: &str) -> Vec<u8> {
        let mut body = vec![0; 16];
        body.extend(named(name));
        request(opcode::CREATE, unique, parent, &body)
    }

    fn rename(unique: u64, parent: u64, old: &str, newdir: u64, new: &str) -> Vec<u8> {
        let mut body = newdir.to_ne_bytes().to_vec();
        body.extend(named(old));
        body.extend(named(new));
        request(opcode::RENAME, unique, parent, &body)
    }

    fn forget(node: u64, count: u64) -> Vec<u8> {
        request(opcode::FORGET, 0, node, &count.to_ne_bytes())
    }

    fn forgotten(message: &[u8]) -> u64 {
        u64_at(message, abi::IN_HEADER_LEN).unwrap()
    }

    fn attr(node: u64, mode: u32, mtime: i64) -> Attr {
        Attr {
            ino: node + 1000,
            mode,
            mtime: (mtime, 0),
            ..Attr::default()
        }
    }

    fn entry(unique: u64, node: u64, mode: u32, valid: Duration) -> Vec<u8> {
        let mut out = abi::Out::with_capacity(ENTRY_LEN);
        abi::entry_out(&mut out, node, 0, valid, valid, &attr(node, mode, 1));
        abi::reply(unique, 0, &out.bytes)
    }

    fn directory(unique: u64, node: u64) -> Vec<u8> {
        entry(unique, node, 0o040_755, SECOND)
    }

    fn error(unique: u64, code: i32) -> Vec<u8> {
        abi::reply(unique, -code, &[])
    }

    /// The host's attributes of directory `node` with modification time `mtime`.
    fn note(names: &Names, node: u64, mtime: i64, now: Instant) {
        let message = abi::attr_note(node, SECOND, &attr(node, 0o040_755, mtime));
        let (noted, valid, attr) = abi::attr_noted(&message).expect("a note");
        assert_eq!((noted, valid), (node, SECOND));
        names.attributes(noted, valid, attr, now);
    }

    fn granted() -> Names {
        let names = Names::default();
        assert!(!names.enabled());
        names.grant(SECOND);
        assert!(names.enabled());
        names
    }

    fn ask(names: &Names, mut message: Vec<u8>, now: Instant) -> Option<Vec<u8>> {
        names.request(&mut message, now)
    }

    /// The node, the validity (entry, attributes) and the modification time of an entry reply.
    fn answer(reply: &[u8]) -> (u64, Duration, Duration, u64) {
        let body = &reply[abi::OUT_HEADER_LEN..];
        assert_eq!(body.len(), ENTRY_LEN);
        assert_eq!(u32_at(reply, 4), Some(0));
        (
            u64_at(body, 0).unwrap(),
            Duration::new(u64_at(body, 16).unwrap(), u32_at(body, 32).unwrap()),
            Duration::new(u64_at(body, 24).unwrap(), u32_at(body, 36).unwrap()),
            u64_at(body, ENTRY_ATTR + 32).unwrap(),
        )
    }

    /// Whether a lookup of `name` in `parent` is answered here. One that is not is answered
    /// by the host with `reply`.
    fn answered(names: &Names, parent: u64, name: &str, now: Instant, reply: &[u8]) -> bool {
        let unique = u64_at(reply, 8).unwrap();
        let here = ask(names, lookup(unique, parent, name), now).is_some();
        if !here {
            names.reply(reply, now);
        }
        here
    }

    #[test]
    fn a_directory_is_answered_only_while_the_hosts_entry_is_valid() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, lookup(1, 1, "lib"), t0), None);
        names.reply(&directory(1, 7), t0 + ms(5));

        let at = t0 + ms(300);
        let reply = ask(&names, lookup(2, 1, "lib"), at).expect("answered");
        assert_eq!(u64_at(&reply, 8), Some(2));
        // The time left since the request went out, for the name and for the attributes,
        // which are the host's.
        assert_eq!(answer(&reply), (7, ms(700), ms(700), 1));
        assert_eq!(
            u64_at(&reply[abi::OUT_HEADER_LEN..], ENTRY_ATTR),
            Some(1007)
        );
        // Another name, another parent, and the same name once the entry expired.
        assert_eq!(ask(&names, lookup(3, 1, "src"), at), None);
        assert_eq!(ask(&names, lookup(4, 2, "lib"), at), None);
        assert_eq!(ask(&names, lookup(5, 1, "lib"), t0 + SECOND), None);
        assert_eq!(names.counts().directories, 1);
    }

    #[test]
    fn files_misses_errors_and_zero_timeouts_are_never_answered() {
        let names = granted();
        let t0 = Instant::now();
        let cases = [
            entry(1, 7, 0o100_644, SECOND),
            entry(1, 0, 0, SECOND),
            error(1, 2),
            entry(1, 7, 0o040_755, Duration::ZERO),
            abi::reply(1, 0, &[0; 16]),
        ];
        for reply in cases {
            assert!(!answered(&names, 1, "a", t0, &reply));
            assert!(!answered(&names, 1, "a", t0, &error(2, 2)), "{reply:?}");
        }
        // A reply that arrives after its entry expired.
        assert_eq!(ask(&names, lookup(1, 1, "a"), t0), None);
        names.reply(&directory(1, 7), t0 + SECOND);
        assert_eq!(ask(&names, lookup(2, 1, "a"), t0 + SECOND), None);
    }

    #[test]
    fn attributes_are_answered_only_while_proven_current() {
        let names = granted();
        let t0 = Instant::now();
        assert!(!answered(&names, 1, "lib", t0, &directory(1, 7)));
        assert!(answered(&names, 1, "lib", t0, &directory(2, 7)));

        // The guest creates a file in the directory: its times change on the host, so what
        // the relay holds is no longer current, neither while the request is on its way…
        assert_eq!(ask(&names, create(3, 7, "a"), t0), None);
        assert_eq!(ask(&names, lookup(4, 1, "lib"), t0), None);
        // …(the host's answer to this lookup may predate the file)…
        names.reply(&directory(4, 7), t0);
        assert_eq!(ask(&names, lookup(5, 1, "lib"), t0), None);
        names.reply(&directory(5, 7), t0);
        // …nor after its reply, unless the host sent the new attributes in front of it.
        names.reply(&entry(3, 9, 0o100_644, SECOND), t0);
        assert_eq!(ask(&names, lookup(6, 1, "lib"), t0), None);
        // The host's entry is current again once nothing was on its way since the request.
        names.reply(&directory(6, 7), t0);
        assert!(answered(&names, 1, "lib", t0, &directory(7, 7)));

        // With the attributes in front of the reply, the next lookup is answered with them,
        // for the timeout counted from when the request went out.
        let at = t0 + ms(100);
        assert_eq!(ask(&names, create(8, 7, "b"), at), None);
        note(&names, 7, 42, at + ms(1));
        names.reply(&entry(8, 10, 0o100_644, SECOND), at + ms(1));
        let reply = ask(&names, lookup(9, 1, "lib"), at + ms(200)).expect("answered");
        assert_eq!(answer(&reply), (7, ms(700), ms(800), 42));

        // Two requests on their way: the attributes in front of the first reply may lack the
        // second file. Those in front of the last reply are current.
        assert_eq!(ask(&names, create(10, 7, "c"), at), None);
        assert_eq!(ask(&names, create(11, 7, "d"), at), None);
        note(&names, 7, 43, at);
        names.reply(&entry(10, 11, 0o100_644, SECOND), at);
        assert_eq!(ask(&names, lookup(12, 1, "lib"), at), None);
        names.reply(&directory(12, 7), at);
        note(&names, 7, 44, at);
        names.reply(&entry(11, 12, 0o100_644, SECOND), at);
        let reply = ask(&names, lookup(13, 1, "lib"), at).expect("answered");
        assert_eq!(answer(&reply).3, 44);

        // A failed request brings no attributes.
        assert_eq!(ask(&names, create(14, 7, "e"), at), None);
        names.reply(&error(14, 13), at);
        assert_eq!(ask(&names, lookup(15, 1, "lib"), at), None);
        names.reply(&directory(15, 7), at);
        assert!(answered(&names, 1, "lib", at, &directory(16, 7)));
    }

    #[test]
    fn every_request_that_may_change_a_directory_makes_its_attributes_unknown() {
        let t0 = Instant::now();
        let set_attr = request(opcode::SETATTR, 10, 7, &[0; 88]);
        let read_dir = request(opcode::READDIR, 10, 7, &[0; 40]);
        let set_xattr = request(opcode::SETXATTR, 10, 7, &[0; 24]);
        let unknown = request(opcode::TMPFILE, 10, 7, &[0; 16]);
        let malformed = request(opcode::SYMLINK, 10, 7, b"no-end");
        let child = mkdir(10, 7, "sub");
        let removal = request(opcode::UNLINK, 10, 7, &named("gone"));
        let moved_in = rename(10, 2, "x", 7, "y");
        let moved_out = rename(10, 7, "x", 2, "y");
        for message in [
            set_attr, read_dir, set_xattr, unknown, malformed, child, removal, moved_in, moved_out,
        ] {
            let names = granted();
            assert!(!answered(&names, 1, "lib", t0, &directory(1, 7)));
            assert!(answered(&names, 1, "lib", t0, &directory(2, 7)));
            assert_eq!(ask(&names, message.clone(), t0), None);
            assert_eq!(ask(&names, lookup(3, 1, "lib"), t0), None, "{message:?}");
            names.reply(&error(10, 0), t0);
            names.reply(&directory(3, 7), t0);
            assert_eq!(ask(&names, lookup(4, 1, "lib"), t0), None, "{message:?}");
        }
        // Requests that only read leave them alone.
        let names = granted();
        assert!(!answered(&names, 1, "lib", t0, &directory(1, 7)));
        for (code, body) in [
            (opcode::GETATTR, vec![0; 16]),
            (opcode::OPENDIR, vec![0; 8]),
            (opcode::RELEASEDIR, vec![0; 24]),
            (opcode::GETXATTR, [vec![0; 8], named("user.a")].concat()),
            (opcode::STATFS, Vec::new()),
            (opcode::STATX, vec![0; 24]),
        ] {
            assert_eq!(ask(&names, request(code, 10, 7, &body), t0), None);
            assert!(ask(&names, lookup(2, 1, "lib"), t0).is_some(), "{code}");
        }
        // Attributes the host sends for a directory nothing is on its way for change nothing.
        note(&names, 7, 99, t0);
        assert_eq!(
            answer(&ask(&names, lookup(3, 1, "lib"), t0).expect("answered")).3,
            1
        );
    }

    #[test]
    fn misses_in_a_new_directory_are_answered_until_the_timeout() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        note(&names, 1, 5, t0 + ms(2));
        names.reply(&directory(1, 7), t0 + ms(2));

        let at = t0 + ms(100);
        let reply = ask(&names, lookup(2, 7, "index.js"), at).expect("answered");
        assert_eq!(answer(&reply), (0, ms(900), Duration::ZERO, 0));
        // The new directory itself is known, with the attributes of its entry.
        assert_eq!(
            answer(&ask(&names, lookup(3, 1, "pkg"), at).expect("answered")),
            (7, ms(900), ms(900), 1)
        );
        // The guest creates the file: from then on the host answers for the name.
        assert_eq!(ask(&names, create(4, 7, "index.js"), at), None);
        assert_eq!(ask(&names, lookup(5, 7, "index.js"), at), None);
        names.reply(&entry(5, 9, 0o100_644, SECOND), at);
        note(&names, 7, 6, at);
        names.reply(&entry(4, 9, 0o100_644, SECOND), at);
        // Other names still miss, and the directory is answered with its new attributes.
        assert!(ask(&names, lookup(6, 7, "README"), at).is_some());
        assert_eq!(
            answer(&ask(&names, lookup(7, 1, "pkg"), at).expect("answered")).3,
            6
        );
        // After the timeout the host answers again.
        assert_eq!(ask(&names, lookup(8, 7, "LICENSE"), t0 + SECOND), None);
        assert_eq!(names.counts().misses, 2);
    }

    #[test]
    fn no_misses_without_a_negative_timeout_or_after_a_failed_mkdir() {
        let names = Names::default();
        names.grant(Duration::ZERO);
        let t0 = Instant::now();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        assert_eq!(ask(&names, lookup(2, 7, "a"), t0), None);

        let names = granted();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&error(1, 17), t0);
        assert_eq!(ask(&names, lookup(2, 1, "pkg"), t0), None);
        // The directory existed: what it holds is unknown.
        names.reply(&directory(2, 7), t0);
        assert_eq!(ask(&names, lookup(3, 7, "a"), t0), None);
    }

    #[test]
    fn every_way_to_add_a_name_hands_it_to_the_host() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        let symlink = request(opcode::SYMLINK, 2, 7, b"link\0target\0");
        let mut link = 9u64.to_ne_bytes().to_vec();
        link.extend(named("hard"));
        let mut mknod = vec![0; 16];
        mknod.extend(named("fifo"));
        for message in [
            symlink,
            request(opcode::LINK, 3, 7, &link),
            request(opcode::MKNOD, 4, 7, &mknod),
            mkdir(5, 7, "sub"),
            rename(6, 1, "elsewhere", 7, "moved"),
            // An exchange leaves a name in both directories.
            rename(7, 7, "back", 1, "other"),
        ] {
            assert_eq!(ask(&names, message, t0), None);
        }
        for name in ["link", "hard", "fifo", "sub", "moved", "back"] {
            assert_eq!(ask(&names, lookup(10, 7, name), t0), None, "{name}");
        }
        assert!(ask(&names, lookup(11, 7, "absent"), t0).is_some());
        // A request this code does not know (`TMPFILE`) ends the answers for the directory.
        assert_eq!(
            ask(&names, request(opcode::TMPFILE, 12, 7, &[0; 16]), t0),
            None
        );
        assert_eq!(ask(&names, lookup(13, 7, "absent2"), t0), None);
    }

    #[test]
    fn a_removed_or_renamed_name_is_dropped_also_for_replies_in_flight() {
        let names = granted();
        let t0 = Instant::now();
        assert!(!answered(&names, 1, "d", t0, &directory(1, 7)));
        assert!(answered(&names, 1, "d", t0, &directory(2, 7)));
        // Other names stay when one is renamed.
        assert_eq!(ask(&names, rename(3, 2, "x", 2, "y"), t0), None);
        names.reply(&error(3, 0), t0);
        assert!(ask(&names, lookup(4, 1, "d"), t0).is_some());
        // A removal: dropped when the request passes. A lookup the host answered before it
        // removed the directory comes back before the removal's reply.
        let rmdir = request(opcode::RMDIR, 5, 3, &named("gone"));
        assert!(!answered(&names, 3, "gone", t0, &directory(6, 8)));
        assert!(answered(&names, 3, "gone", t0, &directory(7, 8)));
        assert_eq!(ask(&names, rmdir, t0), None);
        assert_eq!(
            ask(&names, lookup(8, 3, "gone"), t0),
            None,
            "with the request"
        );
        names.reply(&directory(8, 8), t0);
        names.reply(&error(5, 0), t0);
        assert_eq!(
            ask(&names, lookup(9, 3, "gone"), t0),
            None,
            "with the reply"
        );
        names.reply(&error(9, 2), t0);
        // The other order: the removal's reply first, the older lookup's after it.
        assert_eq!(ask(&names, lookup(10, 4, "e"), t0), None);
        let unlink = request(opcode::UNLINK, 11, 4, &named("e"));
        assert_eq!(ask(&names, unlink, t0), None);
        names.reply(&error(11, 0), t0);
        names.reply(&directory(10, 9), t0);
        assert_eq!(
            ask(&names, lookup(12, 4, "e"), t0),
            None,
            "sent before the removal"
        );
        // Both names of a rename.
        names.reply(&directory(12, 9), t0);
        assert!(ask(&names, lookup(13, 4, "e"), t0).is_some());
        assert_eq!(ask(&names, rename(14, 4, "e", 1, "d"), t0), None);
        assert_eq!(ask(&names, lookup(15, 4, "e"), t0), None);
        assert_eq!(ask(&names, lookup(16, 1, "d"), t0), None);
    }

    #[test]
    fn estale_from_the_host_drops_everything() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        assert!(ask(&names, lookup(2, 1, "pkg"), t0).is_some());
        assert!(ask(&names, lookup(3, 7, "a"), t0).is_some());
        // A lookup in flight is not remembered either.
        assert_eq!(ask(&names, lookup(4, 1, "lib"), t0), None);
        names.reply(&error(99, ESTALE), t0);
        names.reply(&directory(4, 8), t0);
        assert_eq!(ask(&names, lookup(5, 1, "pkg"), t0), None);
        assert_eq!(ask(&names, lookup(6, 7, "b"), t0), None);
        assert_eq!(ask(&names, lookup(7, 1, "lib"), t0), None);
    }

    fn inval_inode(node: u64) -> Vec<u8> {
        let mut out = abi::Out::with_capacity(24);
        out.u64(node).i64(0).i64(0);
        abi::notification(abi::notify::INVAL_INODE, &out.bytes)
    }

    #[test]
    fn host_invalidations_drop_names_attributes_and_the_misses_answered_here() {
        let names = granted();
        let t0 = Instant::now();
        let none = Vec::<Vec<u8>>::new();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        assert!(ask(&names, lookup(2, 7, "a"), t0).is_some());
        assert!(ask(&names, lookup(3, 7, "b"), t0).is_some());
        assert!(ask(&names, lookup(4, 1, "pkg"), t0).is_some());
        // The host reports a change of the directory (its listing or its attributes): the
        // kernel must drop the misses it got from here, and the host answers from now on,
        // also for the directory's attributes.
        let extra = names.notification(&inval_inode(7), t0);
        assert_eq!(extra, vec![inval_entry(7, b"a"), inval_entry(7, b"b")]);
        assert_eq!(ask(&names, lookup(5, 7, "c"), t0), None);
        assert_eq!(names.notification(&inval_inode(7), t0), none);
        assert!(!answered(&names, 1, "pkg", t0, &directory(6, 7)));
        assert!(answered(&names, 1, "pkg", t0, &directory(7, 7)));
        // An entry the host invalidates is dropped, also for a lookup in flight.
        assert_eq!(ask(&names, lookup(8, 1, "lib"), t0), None);
        assert_eq!(names.notification(&inval_entry(1, b"pkg"), t0), none);
        names.reply(&directory(8, 8), t0);
        assert_eq!(ask(&names, lookup(9, 1, "pkg"), t0), None);
        assert_eq!(ask(&names, lookup(10, 1, "lib"), t0), None);
        assert_eq!(names.counts().invalidated, 2);
    }

    #[test]
    fn expired_misses_need_no_invalidation_and_unknown_notifications_drop_all() {
        let names = granted();
        let t0 = Instant::now();
        let none = Vec::<Vec<u8>>::new();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        assert!(ask(&names, lookup(2, 7, "a"), t0).is_some());
        // The kernel's negative entry expired with the directory's time.
        assert_eq!(names.notification(&inval_inode(7), t0 + SECOND), none);

        assert_eq!(ask(&names, mkdir(3, 1, "new"), t0), None);
        names.reply(&directory(3, 9), t0);
        assert!(ask(&names, lookup(4, 9, "a"), t0).is_some());
        let unknown = abi::notification(6, &[0; 16]);
        assert_eq!(names.notification(&unknown, t0), vec![inval_entry(9, b"a")]);
        assert_eq!(ask(&names, lookup(5, 1, "new"), t0), None);
        assert_eq!(ask(&names, lookup(6, 9, "b"), t0), None);
    }

    fn get_attr(unique: u64, node: u64) -> Vec<u8> {
        request(opcode::GETATTR, unique, node, &[0; 16])
    }

    fn attr_out(unique: u64, node: u64, mode: u32, mtime: i64) -> Vec<u8> {
        let mut out = abi::Out::with_capacity(104);
        abi::attr_out(&mut out, SECOND, &attr(node, mode, mtime));
        abi::reply(unique, 0, &out.bytes)
    }

    #[test]
    fn nothing_older_than_what_the_kernel_got_is_answered() {
        let names = granted();
        let t0 = Instant::now();
        let mtime = |names: &Names, unique| {
            ask(names, lookup(unique, 1, "lib"), t0).map(|reply| answer(&reply).3)
        };
        assert!(!answered(&names, 1, "lib", t0, &directory(1, 7)));
        assert_eq!(mtime(&names, 2), Some(1));
        // A `GETATTR` of the directory: the kernel gets newer attributes, and so does the
        // relay.
        assert_eq!(ask(&names, get_attr(3, 7), t0), None);
        names.reply(&attr_out(3, 7, 0o040_755, 50), t0 + ms(10));
        let reply = ask(&names, lookup(4, 1, "lib"), t0 + ms(100)).expect("answered");
        assert_eq!(answer(&reply), (7, ms(900), ms(900), 50));
        // One that crossed a change of the directory, or failed: unknown.
        assert_eq!(ask(&names, get_attr(5, 7), t0), None);
        assert_eq!(ask(&names, create(6, 7, "a"), t0), None);
        note(&names, 7, 51, t0);
        names.reply(&entry(6, 9, 0o100_644, SECOND), t0);
        assert_eq!(mtime(&names, 7), Some(51));
        names.reply(&attr_out(5, 7, 0o040_755, 50), t0);
        assert_eq!(mtime(&names, 8), None);
        names.reply(&directory(8, 7), t0);
        assert_eq!(mtime(&names, 9), Some(1));
        assert_eq!(ask(&names, get_attr(10, 7), t0), None);
        names.reply(&error(10, 2), t0);
        assert_eq!(mtime(&names, 11), None);
        names.reply(&directory(11, 7), t0);
        // A `GETATTR` of a file changes nothing.
        assert_eq!(ask(&names, get_attr(12, 9), t0), None);
        names.reply(&attr_out(12, 9, 0o100_644, 60), t0);
        assert_eq!(mtime(&names, 13), Some(1));

        // The host answers a lookup differently than before: a file now, or nothing.
        for reply in [entry(21, 9, 0o100_644, SECOND), error(21, 2)] {
            assert_eq!(ask(&names, create(20, 7, "b"), t0), None);
            assert_eq!(ask(&names, lookup(21, 1, "lib"), t0), None);
            names.reply(&reply, t0);
            note(&names, 7, 70, t0);
            names.reply(&entry(20, 9, 0o100_644, SECOND), t0);
            assert_eq!(mtime(&names, 22), None, "{reply:?}");
            names.reply(&directory(22, 7), t0);
            assert_eq!(mtime(&names, 23), Some(1));
        }
        // The guest creates a file under the name of a directory known here (which the host
        // can only do if the directory is gone).
        assert_eq!(ask(&names, create(30, 1, "lib"), t0), None);
        assert_eq!(mtime(&names, 31), None);
        names.reply(&directory(31, 7), t0);
        names.reply(&error(30, 21), t0);

        // `READDIRPLUS` of the parent hands the kernel every child afresh: what was learned
        // before is not answered, during the listing or after it.
        assert_eq!(mtime(&names, 41), Some(1));
        let plus = vec![0; 40];
        let listing = request(opcode::READDIRPLUS, 42, 1, &plus);
        assert_eq!(ask(&names, listing, t0), None);
        assert_eq!(mtime(&names, 43), None);
        // An answer the host gave during the listing may be older than the listing.
        names.reply(&directory(43, 7), t0);
        names.reply(&abi::reply(42, 0, &[]), t0);
        assert_eq!(mtime(&names, 44), None);
        names.reply(&directory(44, 7), t0);
        assert_eq!(mtime(&names, 45), Some(1));
        // A plain `READDIR` carries no nodes.
        let listing = request(opcode::READDIR, 46, 1, &plus);
        assert_eq!(ask(&names, listing, t0), None);
        names.reply(&abi::reply(46, 0, &[]), t0);
        assert_eq!(mtime(&names, 47), Some(1));
    }

    #[test]
    fn forget_subtracts_the_references_handed_out_here() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, lookup(1, 1, "d"), t0), None);
        names.reply(&directory(1, 7), t0);
        for unique in 2..5 {
            assert!(ask(&names, lookup(unique, 1, "d"), t0).is_some());
        }
        // The kernel holds 4 references (1 from the host, 3 from here). One goes first.
        let mut one = forget(7, 1);
        assert_eq!(names.request(&mut one, t0), None);
        assert_eq!(forgotten(&one), 0);
        // A forgotten node is no longer answered for.
        assert_eq!(ask(&names, lookup(5, 1, "d"), t0), None);
        names.reply(&directory(5, 7), t0);
        // Now 3 are left in the kernel plus the new one from the host: 2 of them from here.
        let mut rest = forget(7, 4);
        assert_eq!(names.request(&mut rest, t0), None);
        assert_eq!(forgotten(&rest), 2);
        // Nothing left to subtract.
        let mut again = forget(7, 5);
        assert_eq!(names.request(&mut again, t0), None);
        assert_eq!(forgotten(&again), 5);
    }

    #[test]
    fn batch_forget_subtracts_per_node() {
        let names = granted();
        let t0 = Instant::now();
        for (unique, name, node) in [(1, "a", 7), (2, "b", 8)] {
            assert_eq!(ask(&names, lookup(unique, 1, name), t0), None);
            names.reply(&directory(unique, node), t0);
        }
        assert!(ask(&names, lookup(3, 1, "a"), t0).is_some());
        assert!(ask(&names, lookup(4, 1, "a"), t0).is_some());
        assert!(ask(&names, lookup(5, 1, "b"), t0).is_some());
        let mut body = Vec::new();
        body.extend(3u32.to_ne_bytes());
        body.extend(0u32.to_ne_bytes());
        for (node, count) in [(7u64, 3u64), (8, 2), (9, 6)] {
            body.extend(node.to_ne_bytes());
            body.extend(count.to_ne_bytes());
        }
        let mut batch = request(opcode::BATCH_FORGET, 0, 0, &body);
        assert_eq!(names.request(&mut batch, t0), None);
        let counts: Vec<u64> = (0..3)
            .map(|i| u64_at(&batch, abi::IN_HEADER_LEN + 8 + i * 16 + 8).unwrap())
            .collect();
        assert_eq!(counts, [1, 1, 6]);
        assert_eq!(ask(&names, lookup(6, 1, "a"), t0), None);
        // A batch that claims more items than it holds changes what it has and stops.
        let mut short = request(opcode::BATCH_FORGET, 0, 0, &body[..8 + 16]);
        assert_eq!(names.request(&mut short, t0), None);
    }

    #[test]
    fn malformed_messages_are_passed_on() {
        let names = granted();
        let t0 = Instant::now();
        let none = Vec::<Vec<u8>>::new();
        assert_eq!(names.request(&mut [0; 8], t0), None);
        assert_eq!(
            names.request(&mut request(opcode::LOOKUP, 1, 1, b"a/b\0"), t0),
            None
        );
        assert_eq!(
            names.request(&mut request(opcode::FORGET, 0, 1, &[]), t0),
            None
        );
        names.reply(&[0; 4], t0);
        names.reply(&abi::reply(1, 0, &[1; 8]), t0);
        names.attributes(7, SECOND, &[0; 3], t0);
        assert_eq!(names.notification(&[0; 4], t0), none);
        let short = abi::notification(abi::notify::INVAL_ENTRY, &[0; 4]);
        assert_eq!(names.notification(&short, t0), none);
        assert_eq!(abi::attr_noted(&abi::names_grant(SECOND)), None);
        assert_eq!(abi::names_granted(&inval_inode(7)), None);
    }

    #[test]
    fn the_tables_stay_bounded() {
        let names = granted();
        let t0 = Instant::now();
        assert_eq!(ask(&names, mkdir(1, 1, "pkg"), t0), None);
        names.reply(&directory(1, 7), t0);
        for index in 0..MAX_DENIED + 10 {
            let _ = ask(&names, lookup(10, 7, &format!("f{index}")), t0);
        }
        assert_eq!(names.counts().misses, MAX_DENIED as u64);
        names.reply(&error(10, 2), t0);
        // More new directories than are remembered: the rest is simply not answered for.
        for index in 0..MAX_FRESH as u64 + 5 {
            assert_eq!(ask(&names, mkdir(1, 3, &format!("d{index}")), t0), None);
            names.reply(&directory(1, 1000 + index), t0);
        }
        assert!(names.lock().fresh.len() <= MAX_FRESH);
        // More changed nodes than are counted: idle ones are dropped, and attributes read
        // before that are not trusted.
        assert_eq!(ask(&names, lookup(2, 1, "lib"), t0), None);
        for node in 0..MAX_CHANGED as u64 + 5 {
            let set_attr = request(opcode::SETATTR, 3, 100_000 + node, &[0; 88]);
            assert_eq!(ask(&names, set_attr, t0), None);
            names.reply(&error(3, 0), t0);
        }
        assert!(names.lock().changed.len() <= MAX_CHANGED);
        names.reply(&directory(2, 8), t0);
        assert_eq!(ask(&names, lookup(4, 1, "lib"), t0), None);
        names.reply(&directory(4, 8), t0);
        assert!(ask(&names, lookup(5, 1, "lib"), t0).is_some());
    }

    #[test]
    fn too_many_requests_on_their_way_end_the_answers_but_not_the_counting() {
        let names = granted();
        let t0 = Instant::now();
        assert!(!answered(&names, 1, "d", t0, &directory(1, 7)));
        assert!(answered(&names, 1, "d", t0, &directory(2, 7)));
        // Requests whose replies never come: not a kernel. Nothing is answered any more.
        for index in 0..=MAX_PENDING as u64 {
            assert_eq!(ask(&names, lookup(100 + index, 2, "x"), t0), None);
        }
        assert!(names.lock().pending.len() <= MAX_PENDING);
        assert_eq!(ask(&names, lookup(3, 1, "d"), t0), None);
        names.reply(&directory(3, 7), t0);
        assert_eq!(ask(&names, lookup(4, 1, "d"), t0), None);
        assert_eq!(ask(&names, mkdir(5, 1, "new"), t0), None);
        names.reply(&directory(5, 9), t0);
        assert_eq!(ask(&names, lookup(6, 9, "a"), t0), None);
        // The reference handed out before is still subtracted.
        let mut all = forget(7, 3);
        assert_eq!(names.request(&mut all, t0), None);
        assert_eq!(forgotten(&all), 2);
    }
}
