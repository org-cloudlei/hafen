//! The file server: answers FUSE requests from the guest with operations on one host directory.
//!
//! ## Staying inside the share
//!
//! Every inode the guest knows is a [`Node`]. Directories keep an open descriptor; everything
//! else is reached through its parent directory's descriptor and its name, with the `*at` calls
//! and `O_NOFOLLOW`/`AT_SYMLINK_NOFOLLOW`. Names from the guest never contain `/` and are never
//! `.` or `..` (checked when parsing), so no operation resolves more than one component, and a
//! symbolic link is never followed on the host: the guest kernel resolves links itself. Device
//! files and FIFOs on the host are never opened (`O_NONBLOCK`, then a type check). Creating
//! device nodes is refused.
//!
//! ## Caches and invalidation
//!
//! What the guest may cache is the [`Profile`]. With long timeouts the host's changes must be
//! pushed into the guest: [`Server::invalidate`] takes the host paths `FSEvents` reported and
//! sends `FUSE_NOTIFY_INVAL_ENTRY` for names whose target changed or disappeared, for negative
//! entries the guest may hold, and `FUSE_NOTIFY_INVAL_INODE` (attributes and pages) for
//! inodes that still exist. Notifications go through the [`Notifier`] the session installs; it
//! must not share a lock with replies (the kernel may block a notification until a pending
//! request of the same directory is answered).
//!
//! ## Writing new files
//!
//! A handle that `CREATE` opens write-only on a file it just created is answered with
//! `FOPEN_DIRECT_IO`: the guest sends its writes straight to the server instead of copying them
//! through its page cache first. That saves two kinds of synchronous requests per new file
//! that the page-cache path costs and that carry nothing: the `security.capability` query
//! before the first write (this server never stores `security.*` attributes, and with
//! `HANDLE_KILLPRIV_V2` it clears setuid/setgid itself on `WRITE_KILL_SUIDGID`, which the
//! guest sets under the same condition on both paths), and the second `WRITE` the page-cache
//! path sends whenever a write starts inside a page that an earlier write filled only partly.
//! Nothing else changes for the guest: a write-only handle can neither be read nor mapped,
//! other opens of the file keep the page cache (the kernel writes back their dirty pages before
//! and drops their pages after each range written this way), every write is still on the host
//! when the call returns, and the profile's timeouts are untouched.
//!
//! ## Ownership
//!
//! Like Virtualization.framework's server, the guest sees every file as owned by the
//! configured ids (root by default); files are created as the server's user. `chown` to those
//! ids succeeds without a change; to any other ids it fails with `EPERM`.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, Timespec, Timestamps};
use rustix::io::Errno;

use crate::abi::{self, Attr, Op, Out, Request, fattr, fopen, init};
use crate::cache::{Cache, Generations, Stamp};
use crate::host::{self, linux};
use crate::stats::Stats;

/// The root's node id (`FUSE_ROOT_ID`).
pub const ROOT_ID: u64 = 1;

/// What the guest may cache and which FUSE features the server negotiates.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent FUSE feature switches, each measured on its own"
)]
pub struct Profile {
    /// How long the guest may trust a name → inode mapping.
    pub entry_timeout: Duration,
    /// How long the guest may trust an inode's attributes.
    pub attr_timeout: Duration,
    /// The same for a directory's attributes, which the guest needs for the permission check
    /// of every path component. Equal to [`attr_timeout`](Self::attr_timeout) except with
    /// [`validated_names`](Self::validated_names).
    pub dir_attr_timeout: Duration,
    /// How long the guest may trust that a name does not exist; `None` answers misses with
    /// `ENOENT`, which the guest does not cache.
    pub negative_timeout: Option<Duration>,
    /// `FUSE_WRITEBACK_CACHE`: writes collect in the guest's page cache. **Not coherent** with
    /// files the host changes while the guest has them cached: with it, the guest kernel keeps
    /// its own size and mtime of a cached regular file and ignores the host's (see
    /// `tests/mount.rs`, `writeback_keeps_a_stale_size`). Never on by default.
    pub writeback_cache: bool,
    /// `FUSE_HANDLE_KILLPRIV_V2`: the server clears setuid/setgid itself, the guest stops
    /// asking for `security.capability` before every write.
    pub killpriv_v2: bool,
    /// Answer `FLUSH` (every `close`); `false` answers `ENOSYS` once and the guest stops
    /// sending it. The data is on the host after every `WRITE` either way.
    pub flush: bool,
    /// `FOPEN_KEEP_CACHE`/`FOPEN_CACHE_DIR`: the guest keeps file pages and directory listings
    /// across opens. Only coherent with invalidation from `FSEvents`.
    pub keep_cache: bool,
    /// `FOPEN_KEEP_CACHE` per open, only while the host proves the file's data unchanged by its
    /// data generation ([`crate::cache`], [`Config::generations`]). Without a generation source
    /// nothing is kept. Experimental (#79).
    pub validated_cache: bool,
    /// `FUSE_DO_READDIRPLUS`: directory listings carry attributes.
    pub readdirplus: bool,
    /// The guest's relay may answer two kinds of `LOOKUP` itself, from what the host told it
    /// within the timeouts above ([`crate::names`]): the forced revalidation of a directory
    /// entry, and a miss in a directory the guest created less than
    /// [`negative_timeout`](Self::negative_timeout) ago. Used only on a stream transport,
    /// after the relay offered it. Experimental (#43).
    pub relay_names: bool,
    /// Largest `WRITE` (and `READ`) in bytes.
    pub max_write: u32,
}

impl Profile {
    /// What Virtualization.framework's server was measured to do (`bench/fs.md`): 1 s entry
    /// and attribute timeouts, no negative entries, no write-back cache, no
    /// `HANDLE_KILLPRIV_V2`, `FLUSH` implemented, no cache across opens. The baseline for
    /// request counts.
    #[must_use]
    pub fn apple() -> Self {
        Self {
            entry_timeout: Duration::from_secs(1),
            attr_timeout: Duration::from_secs(1),
            dir_attr_timeout: Duration::from_secs(1),
            negative_timeout: None,
            writeback_cache: false,
            killpriv_v2: false,
            flush: true,
            keep_cache: false,
            validated_cache: false,
            readdirplus: false,
            relay_names: false,
            max_write: 1 << 20,
        }
    }

    /// The same timeouts as [`apple`](Self::apple) (coherent without invalidation), but no
    /// `FLUSH`, `HANDLE_KILLPRIV_V2` and negative entries for 1 s, the same staleness the
    /// guest accepts for positive entries today.
    #[must_use]
    pub fn lean() -> Self {
        Self {
            negative_timeout: Some(Duration::from_secs(1)),
            killpriv_v2: true,
            flush: false,
            readdirplus: true,
            ..Self::apple()
        }
    }

    /// [`lean`](Self::lean) with longer timeouts and caches across opens: only for a server
    /// that gets every host change through [`Server::invalidate`].
    #[must_use]
    pub fn notified() -> Self {
        Self {
            entry_timeout: Duration::from_secs(10),
            attr_timeout: Duration::from_secs(10),
            dir_attr_timeout: Duration::from_secs(10),
            negative_timeout: Some(Duration::from_secs(10)),
            keep_cache: true,
            ..Self::lean()
        }
    }

    /// [`lean`](Self::lean) whose opens keep the guest's pages only while the host's data
    /// generation proves the file unchanged ([`crate::cache`]). Entries and attributes are not
    /// cached at all and misses answer `ENOENT`: every open looks the path up again, sees a
    /// replacement or a new size at once, and checks permissions on fresh attributes, without
    /// relying on invalidation from `FSEvents` or on a timeout. Experimental (#79).
    #[must_use]
    pub fn validated() -> Self {
        Self {
            entry_timeout: Duration::ZERO,
            attr_timeout: Duration::ZERO,
            dir_attr_timeout: Duration::ZERO,
            negative_timeout: None,
            validated_cache: true,
            ..Self::lean()
        }
    }

    /// [`validated`](Self::validated) with the names of [`lean`](Self::lean): entries, misses
    /// and the attributes of directories are trusted for 1 s, the attributes of everything
    /// else not at all. A path walk then costs no request per component, while every `stat`
    /// and every open of a file still fetches its size and times from the host, which is what
    /// the validated cache needs (a kept page beyond a stale size would be wrong data, a stale
    /// name only is an old path). A file replaced on the host is still seen at once: `OPEN`
    /// and `GETATTR` find another inode behind the name and answer `ESTALE`, and the guest
    /// looks the path up again. That check is made at the name the node was looked up by
    /// last, so the name of a file with several hard links is not trusted at all (as in
    /// `validated`), and a name that got a sibling later is checked as well
    /// (`former_names_hold`). What is bounded by the timeout instead of seen at once, as in
    /// `lean` and on virtiofs: a new name where the guest cached a miss, and a renamed or
    /// replaced parent directory. Experimental (#43).
    #[must_use]
    pub fn validated_names() -> Self {
        Self {
            entry_timeout: Duration::from_secs(1),
            dir_attr_timeout: Duration::from_secs(1),
            negative_timeout: Some(Duration::from_secs(1)),
            ..Self::validated()
        }
    }

    /// The profile named `name`: `apple`, `lean`, `validated` or `notified`, followed by any of
    /// these suffixes, each at most once:
    ///
    /// - `+names` (only `validated`): [`validated_names`](Self::validated_names);
    /// - `+relay`: [`relay_names`](Self::relay_names), for profiles that cache names;
    /// - `+writeback`: the (incoherent) write-back cache for experiments, except with
    ///   `validated`, whose cache it would defeat.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        let mut parts = name.split('+');
        let base = parts.next()?;
        let mut profile = match base {
            "apple" => Self::apple(),
            "lean" => Self::lean(),
            "validated" => Self::validated(),
            "notified" => Self::notified(),
            _ => return None,
        };
        let mut seen = Vec::new();
        for part in parts {
            if seen.contains(&part) {
                return None;
            }
            seen.push(part);
        }
        if seen.contains(&"names") {
            if base != "validated" {
                return None;
            }
            profile = Self::validated_names();
        }
        for part in seen {
            match part {
                "names" => {}
                "relay" if !profile.entry_timeout.is_zero() => profile.relay_names = true,
                "writeback" if base != "validated" => profile.writeback_cache = true,
                _ => return None,
            }
        }
        Some(profile)
    }
}

/// Server configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Caching and features.
    pub profile: Profile,
    /// Owner the guest sees for every file.
    pub uid: u32,
    /// Group the guest sees for every file.
    pub gid: u32,
    /// Refuse every change.
    pub read_only: bool,
    /// The host's data generations, for [`Profile::validated_cache`]. `None` keeps nothing.
    pub generations: Option<Arc<dyn Generations>>,
    /// The guest's relay has a private read-only mount of the same directory and may offer
    /// verified backing reads ([`abi::ReadHint`]). Used only after the relay's
    /// [`abi::HAFEN_BACKING_READY`]; experimental (#79).
    pub backing: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: Profile::apple(),
            uid: 0,
            gid: 0,
            read_only: false,
            generations: None,
            backing: false,
        }
    }
}

/// Where notifications for the guest go (the session's writer).
pub trait Notifier: Send + Sync {
    /// Sends one complete notification message.
    ///
    /// # Errors
    ///
    /// The transport's error.
    fn notify(&self, message: &[u8]) -> std::io::Result<()>;

    /// Returns once the kernel has processed every notification sent before.
    ///
    /// # Errors
    ///
    /// The transport's error, or a timeout.
    fn barrier(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The host identity of a file: device and inode number.
type Key = (u64, u64);

/// An inode the guest knows.
#[derive(Debug)]
struct Node {
    key: Key,
    /// Open descriptor for directories (and the root).
    dir: Option<OwnedFd>,
    /// Where the node was last seen: parent node and name. `None` after it was removed.
    loc: Mutex<Option<(u64, OsString)>>,
    /// Until when the guest may trust its entry for `loc` without asking again. `None` if it
    /// was handed out with no timeout.
    trusted: Mutex<Option<Instant>>,
}

/// The inode table, under one lock.
#[derive(Debug, Default)]
struct Table {
    nodes: HashMap<u64, (Arc<Node>, u64)>,
    by_key: HashMap<Key, u64>,
    children: HashMap<(u64, OsString), u64>,
    /// Names answered as missing with a negative timeout, until that expires.
    negative: HashMap<(u64, OsString), Instant>,
    /// Earlier names of nodes that have another location by now (a hard link looked up
    /// later), which the guest may still trust until the instant given: the file each led to.
    /// Only with [`Profile::validated_cache`], see [`Server::former_names_hold`].
    former: HashMap<(u64, OsString), (Key, Instant)>,
    /// The names in `former` by file. May name entries that are gone from `former`.
    former_of: HashMap<Key, Vec<(u64, OsString)>>,
    /// Size of `former` after it was last cleared of expired names.
    former_swept: usize,
    next: u64,
}

impl Table {
    /// Notes that the guest may trust `name` to lead to the file `key` until `until`, although
    /// the node of that file is somewhere else now.
    fn keep_former(&mut self, name: (u64, OsString), key: Key, until: Instant, now: Instant) {
        if self.former.len() >= 2 * self.former_swept.max(64) {
            self.former.retain(|_, (_, until)| *until > now);
            let former = &self.former;
            self.former_of.retain(|key, names| {
                names.retain(|name| former.get(name).is_some_and(|(of, _)| of == key));
                !names.is_empty()
            });
            self.former_swept = self.former.len();
        }
        let names = self.former_of.entry(key).or_default();
        if !names.contains(&name) {
            names.push(name.clone());
        }
        self.former.insert(name, (key, until));
    }
}

/// An open file or directory.
#[derive(Debug)]
enum Handle {
    File {
        file: File,
        /// The node the file was opened as.
        node: u64,
        /// Device and inode number of `file` (fixed for an open descriptor).
        key: Key,
    },
    Dir {
        node: u64,
        entries: Mutex<Option<Vec<DirEntry>>>,
    },
}

#[derive(Debug, Clone)]
struct DirEntry {
    name: OsString,
    ino: u64,
    kind: u32,
}

/// Result of an operation: a reply body or a Linux error number.
type Reply = Result<Vec<u8>, i32>;

/// The file server for one shared directory.
#[derive(Debug)]
pub struct Server {
    config: Config,
    table: Mutex<Table>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_handle: AtomicU64,
    /// Negotiated `INIT` flags.
    flags: AtomicU64,
    notifier: OnceLock<Arc<dyn Notifier>>,
    stats: Stats,
    /// Which versions the guest's page cache holds ([`Profile::validated_cache`]).
    cache: Cache,
    /// Verified backing reads, once the relay offered them.
    backing: Backing,
    /// The relay answers names itself and wants [`abi::HAFEN_ATTR`] ([`Self::grant_names`]).
    names: std::sync::atomic::AtomicBool,
}

/// State of the verified backing reads ([`Config::backing`]).
#[derive(Debug, Default)]
struct Backing {
    /// The relay offered [`abi::BACKING_VERSION`] and [`Config::backing`] is set.
    active: std::sync::atomic::AtomicBool,
    /// Secret the digest seeds derive from; 0 if none could be drawn (no hints then).
    secret: u64,
    /// Hints sent.
    seeds: AtomicU64,
    /// `READ`s answered with data after a hint (the relay's [`abi::HAFEN_READ_DIRECT`]).
    direct: AtomicU64,
}

/// Smallest `READ` answered with a hint: below it, the data over the stream costs less than
/// the relay's read from its backing.
const MIN_HINT_LEN: usize = 64 * 1024;

/// The finalizer of `SplitMix64`: spreads a counter into a seed.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A secret from the system's random source; 0 if there is none.
fn random_secret() -> u64 {
    use std::io::Read as _;
    let mut bytes = [0; 8];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_or(0, |()| u64::from_ne_bytes(bytes))
}

impl std::fmt::Debug for dyn Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Notifier")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn errno(error: Errno) -> i32 {
    host::linux_errno(error)
}

/// Converts host timestamps and sizes, whose field types differ between platforms.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::unnecessary_cast,
    clippy::cast_lossless,
    reason = "stat field widths differ between macOS and Linux; values are in range"
)]
fn attr_of(st: &Stat, uid: u32, gid: u32) -> Attr {
    Attr {
        ino: st.st_ino as u64,
        size: st.st_size as u64,
        blocks: st.st_blocks as u64,
        atime: (st.st_atime as i64, st.st_atime_nsec as u32),
        mtime: (st.st_mtime as i64, st.st_mtime_nsec as u32),
        ctime: (st.st_ctime as i64, st.st_ctime_nsec as u32),
        mode: st.st_mode as u32,
        nlink: st.st_nlink as u32,
        uid,
        gid,
        rdev: st.st_rdev as u32,
        blksize: st.st_blksize as u32,
    }
}

#[allow(
    clippy::cast_sign_loss,
    clippy::unnecessary_cast,
    reason = "device and inode numbers are unsigned on every platform"
)]
fn key_of(st: &Stat) -> Key {
    (st.st_dev as u64, st.st_ino as u64)
}

#[allow(clippy::unnecessary_cast, reason = "mode is u16 on macOS")]
fn file_type(st: &Stat) -> FileType {
    FileType::from_raw_mode(st.st_mode as rustix::fs::RawMode)
}

#[allow(
    clippy::unnecessary_fallible_conversions,
    clippy::useless_conversion,
    reason = "mode is u16 on macOS, u32 on Linux"
)]
fn mode_of(st: &Stat) -> u32 {
    u32::from(st.st_mode)
}

impl Server {
    /// A server for the directory `root`.
    ///
    /// # Errors
    ///
    /// The host's error if `root` cannot be opened as a directory.
    pub fn new(root: &Path, config: Config) -> std::io::Result<Self> {
        let fd = rustix::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let st = rustix::fs::fstat(&fd)?;
        let mut table = Table {
            next: ROOT_ID + 1,
            ..Table::default()
        };
        let node = Arc::new(Node {
            key: key_of(&st),
            dir: Some(fd),
            loc: Mutex::new(None),
            trusted: Mutex::new(None),
        });
        table.by_key.insert(node.key, ROOT_ID);
        table.nodes.insert(ROOT_ID, (node, 1));
        Ok(Self {
            table: Mutex::new(table),
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            flags: AtomicU64::new(0),
            notifier: OnceLock::new(),
            stats: Stats::default(),
            cache: Cache::default(),
            backing: Backing {
                secret: if config.backing { random_secret() } else { 0 },
                ..Backing::default()
            },
            names: std::sync::atomic::AtomicBool::new(false),
            config,
        })
    }

    /// The relay offered verified backing reads in `version` ([`abi::HAFEN_BACKING_READY`]).
    /// Accepted only for [`abi::BACKING_VERSION`], with [`Config::backing`] and a secret;
    /// returns whether hints are used from now on.
    pub fn accept_backing(&self, version: u32) -> bool {
        let accepted =
            self.config.backing && version == abi::BACKING_VERSION && self.backing.secret != 0;
        if accepted {
            self.backing.active.store(true, Ordering::SeqCst);
        }
        accepted
    }

    /// The relay offered to answer names itself in `version` ([`abi::HAFEN_NAMES_READY`]).
    /// Granted only for [`abi::NAMES_VERSION`] and with [`Profile::relay_names`]; returns the
    /// negative timeout to grant. From then on [`Self::changed_directories`] names the
    /// directories whose attributes the relay needs.
    pub fn grant_names(&self, version: u32) -> Option<Duration> {
        let profile = &self.config.profile;
        if !profile.relay_names || version != abi::NAMES_VERSION {
            return None;
        }
        self.names.store(true, Ordering::SeqCst);
        Some(profile.negative_timeout.unwrap_or_default())
    }

    /// The directories that the request `message` changed, given its `reply`: the parent of a
    /// name that was created or removed, both parents of a rename. Empty unless the relay
    /// answers names ([`Self::grant_names`]) and the request succeeded. The session sends
    /// [`Self::attribute_notes`] for them in front of the reply.
    #[must_use]
    pub fn changed_directories(&self, message: &[u8], reply: &[u8]) -> [u64; 2] {
        let unchanged = [0; 2];
        if !self.names.load(Ordering::Relaxed) || reply.get(4..8) != Some(&[0; 4][..]) {
            return unchanged;
        }
        let Ok(request) = Request::parse(message) else {
            return unchanged;
        };
        let node = request.header.nodeid;
        match request.op {
            Op::Create { .. }
            | Op::Mkdir { .. }
            | Op::Mknod { .. }
            | Op::Symlink { .. }
            | Op::Link { .. }
            | Op::Unlink { .. }
            | Op::Rmdir { .. } => [node, 0],
            Op::Rename { newdir, .. } => [node, if newdir == node { 0 } else { newdir }],
            _ => unchanged,
        }
    }

    /// The [`abi::HAFEN_ATTR`] messages with the current attributes of the directories
    /// `nodes` (0: unchanged), one after the other. A directory that is gone has unchanged; the relay
    /// then asks the host again.
    #[must_use]
    pub fn attribute_notes(&self, nodes: [u64; 2]) -> Vec<u8> {
        let mut out = Vec::new();
        for id in nodes {
            if id == 0 {
                continue;
            }
            let Ok(node) = self.node(id) else { continue };
            let Some(dir) = &node.dir else { continue };
            if let Ok(st) = rustix::fs::fstat(dir) {
                let valid = self.config.profile.dir_attr_timeout;
                out.extend(abi::attr_note(id, valid, &self.attr(&st)));
            }
        }
        out
    }

    /// Whether the relay's backing reads were accepted.
    #[must_use]
    pub fn backing_active(&self) -> bool {
        self.backing.active.load(Ordering::Relaxed)
    }

    /// Hints sent and `READ`s the relay asked to be answered with data after a hint.
    #[must_use]
    pub fn backing_counts(&self) -> (u64, u64) {
        (
            self.backing.seeds.load(Ordering::Relaxed),
            self.backing.direct.load(Ordering::Relaxed),
        )
    }

    /// Request counters.
    #[must_use]
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The profile in use.
    #[must_use]
    pub fn profile(&self) -> &Profile {
        &self.config.profile
    }

    /// Installs where notifications go; the first call wins.
    pub fn set_notifier(&self, notifier: Arc<dyn Notifier>) {
        let _ = self.notifier.set(notifier);
    }

    /// Number of inodes the guest holds (the root included).
    #[must_use]
    pub fn nodes(&self) -> usize {
        lock(&self.table).nodes.len()
    }

    /// Answers one message; `None` for messages without a reply (`FORGET`, `INTERRUPT`).
    #[must_use]
    pub fn handle(&self, message: &[u8]) -> Option<Vec<u8>> {
        let started = Instant::now();
        let header = abi::InHeader::parse(message).ok()?;
        if header.opcode == abi::HAFEN_READ_DIRECT {
            // The relay could not use a hint: answer the `READ` with its data.
            if !self.backing.active.load(Ordering::SeqCst) {
                return Some(abi::reply(header.unique, -linux::EINVAL, &[]));
            }
            self.backing.direct.fetch_add(1, Ordering::Relaxed);
            let mut read = message.to_vec();
            read[4..8].copy_from_slice(&abi::opcode::READ.to_ne_bytes());
            return self.handle_with(&read, started, false);
        }
        self.handle_with(message, started, true)
    }

    fn handle_with(&self, message: &[u8], started: Instant, hints: bool) -> Option<Vec<u8>> {
        let Ok(request) = Request::parse(message) else {
            let header = abi::InHeader::parse(message).ok()?;
            return Some(abi::reply(header.unique, -linux::EINVAL, &[]));
        };
        let unique = request.header.unique;
        let opcode = request.header.opcode;
        if let Op::Read { fh, offset, size } = request.op
            && hints
            && self.backing.active.load(Ordering::SeqCst)
        {
            let result = self.read_or_hint(unique, fh, offset, size);
            self.stats
                .record(opcode, started.elapsed(), result.is_err());
            return Some(result.unwrap_or_else(|code| abi::reply(unique, -code, &[])));
        }
        let result = self.dispatch(&request);
        self.stats
            .record(opcode, started.elapsed(), matches!(result, Some(Err(_))));
        result.map(|r| match r {
            Ok(body) => abi::reply(unique, 0, &body),
            Err(code) => abi::reply(unique, -code, &[]),
        })
    }

    #[allow(clippy::too_many_lines, reason = "one arm per opcode")]
    fn dispatch(&self, request: &Request<'_>) -> Option<Reply> {
        let node = request.header.nodeid;
        let writes = matches!(
            request.op,
            Op::SetAttr(_)
                | Op::Symlink { .. }
                | Op::Mknod { .. }
                | Op::Mkdir { .. }
                | Op::Unlink { .. }
                | Op::Rmdir { .. }
                | Op::Rename { .. }
                | Op::Link { .. }
                | Op::Create { .. }
                | Op::Write { .. }
                | Op::SetXattr { .. }
                | Op::RemoveXattr { .. }
                | Op::Fallocate { .. }
        );
        if writes && self.config.read_only {
            return Some(Err(linux::EROFS));
        }
        Some(match &request.op {
            Op::Init {
                major,
                minor,
                max_readahead,
                flags,
            } => self.init(*major, *minor, *max_readahead, *flags),
            Op::Lookup { name } => self.lookup(node, name),
            Op::Forget { nlookup } => {
                self.forget(node, *nlookup);
                return None;
            }
            Op::BatchForget { items } => {
                for &(node, nlookup) in items {
                    self.forget(node, nlookup);
                }
                return None;
            }
            Op::Interrupt => return None,
            Op::GetAttr { fh } => self.getattr(node, *fh),
            Op::SetAttr(set) => self.setattr(node, set),
            Op::ReadLink => self.readlink(node),
            Op::Symlink { name, target } => self.symlink(node, name, target),
            Op::Mknod {
                name, mode, rdev, ..
            } => self.mknod(node, name, *mode, *rdev),
            Op::Mkdir { name, mode, .. } => self.mkdir(node, name, *mode),
            Op::Unlink { name } => self.remove(node, name, false),
            Op::Rmdir { name } => self.remove(node, name, true),
            Op::Rename {
                newdir,
                flags,
                old,
                new,
            } => self.rename(node, old, *newdir, new, *flags),
            Op::Link { oldnodeid, name } => self.link(*oldnodeid, node, name),
            Op::Open { flags, open_flags } => self.open(node, *flags, *open_flags),
            Op::Create {
                name,
                flags,
                mode,
                open_flags,
                ..
            } => self.create(node, name, *flags, *mode, *open_flags),
            Op::Read { fh, offset, size } => self.read(*fh, *offset, *size),
            Op::Write {
                fh,
                offset,
                write_flags,
                data,
            } => self.write(*fh, *offset, *write_flags, data),
            Op::StatFs => self.statfs(),
            Op::Release { fh } | Op::ReleaseDir { fh } => {
                let handle = lock(&self.handles).remove(fh);
                if let (Some(cache), Some(handle)) = (self.cache(), handle)
                    && let Handle::File { node, .. } = &*handle
                {
                    cache.release(*node, *fh);
                }
                Ok(Vec::new())
            }
            Op::Fsync { fh, datasync } => self.fsync(*fh, *datasync),
            Op::Flush { .. } => {
                if self.config.profile.flush {
                    Ok(Vec::new())
                } else {
                    Err(linux::ENOSYS)
                }
            }
            Op::OpenDir => self.opendir(node),
            Op::ReadDir {
                fh,
                offset,
                size,
                plus,
            } => self.readdir(*fh, *offset, *size, *plus),
            Op::GetXattr { name, size } => self.getxattr(node, name, *size),
            Op::ListXattr { size } => self.listxattr(node, *size),
            Op::SetXattr { name, value, flags } => self.setxattr(node, name, value, *flags),
            Op::RemoveXattr { name } => self.removexattr(node, name),
            // Directory data reaches the host with each call; nothing to do at shutdown.
            Op::FsyncDir { .. } | Op::Destroy => Ok(Vec::new()),
            // ACCESS: the mount uses default_permissions, the kernel checks itself.
            // FALLOCATE, LSEEK and the rest: the kernel falls back to generic behavior.
            Op::Access { .. } | Op::Fallocate { .. } | Op::Lseek { .. } | Op::Unsupported => {
                Err(linux::ENOSYS)
            }
        })
    }

    fn init(&self, major: u32, minor: u32, max_readahead: u32, kernel_flags: u32) -> Reply {
        if major != abi::KERNEL_VERSION || minor < abi::MIN_MINOR {
            tracing::warn!(major, minor, "unsupported FUSE protocol version");
            return Err(linux::EPROTO);
        }
        let p = &self.config.profile;
        let mut want = init::ASYNC_READ
            | init::ATOMIC_O_TRUNC
            | init::BIG_WRITES
            | init::MAX_PAGES
            | init::PARALLEL_DIROPS
            | init::CACHE_SYMLINKS;
        if p.writeback_cache {
            want |= init::WRITEBACK_CACHE;
        }
        if p.killpriv_v2 {
            want |= init::HANDLE_KILLPRIV_V2;
        }
        if p.readdirplus {
            want |= init::DO_READDIRPLUS | init::READDIRPLUS_AUTO;
        }
        if p.keep_cache {
            want |= init::AUTO_INVAL_DATA;
        }
        let flags = want & kernel_flags;
        self.flags.store(u64::from(flags), Ordering::SeqCst);
        let max_pages = u16::try_from(p.max_write.div_ceil(4096)).unwrap_or(u16::MAX);
        let mut out = Out::with_capacity(64);
        out.u32(abi::KERNEL_VERSION)
            .u32(minor.min(abi::MAX_MINOR))
            .u32(max_readahead)
            .u32(flags)
            .u16(64) // max_background
            .u16(48) // congestion_threshold
            .u32(p.max_write)
            .u32(1) // time_gran: nanoseconds
            .u16(max_pages)
            .u16(0) // map_alignment
            .u32(0) // flags2
            .u32(0); // max_stack_depth
        for _ in 0..6 {
            out.u32(0);
        }
        tracing::debug!(
            minor,
            flags = format_args!("{flags:#x}"),
            "FUSE session initialized"
        );
        Ok(out.bytes)
    }

    fn negotiated(&self, flag: u32) -> bool {
        self.flags.load(Ordering::SeqCst) & u64::from(flag) != 0
    }

    fn node(&self, id: u64) -> Result<Arc<Node>, i32> {
        lock(&self.table)
            .nodes
            .get(&id)
            .map(|(node, _)| Arc::clone(node))
            .ok_or(linux::ESTALE)
    }

    /// The directory descriptor of a directory node.
    fn dir_of(node: &Node) -> Result<BorrowedFd<'_>, i32> {
        node.dir.as_ref().map(AsFd::as_fd).ok_or(linux::ENOTDIR)
    }

    /// Parent node and name of a non-root node, or `ESTALE`/`ENOENT`.
    fn location(&self, node: &Node) -> Result<(Arc<Node>, OsString), i32> {
        let loc = lock(&node.loc).clone().ok_or(linux::ENOENT)?;
        if !self.former_names_hold(node) {
            return Err(linux::ESTALE);
        }
        Ok((self.node(loc.0)?, loc.1))
    }

    /// Current host attributes of `node`, checked to still be the same file.
    fn stat_node(&self, node: &Node) -> Result<Stat, i32> {
        if let Some(dir) = &node.dir {
            return rustix::fs::fstat(dir).map_err(errno);
        }
        let (parent, name) = self.location(node)?;
        let st = rustix::fs::statat(Self::dir_of(&parent)?, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(errno)?;
        if key_of(&st) != node.key {
            return Err(linux::ESTALE);
        }
        Ok(st)
    }

    fn attr(&self, st: &Stat) -> Attr {
        attr_of(st, self.config.uid, self.config.gid)
    }

    /// Registers a lookup of `name` in `parent` that found `st`: one more reference for the
    /// guest. Returns the node id.
    fn remember(&self, parent: &Node, parent_id: u64, name: &OsStr, st: &Stat) -> Result<u64, i32> {
        let key = key_of(st);
        // Open a directory before taking the lock (a system call).
        let existing = lock(&self.table).by_key.get(&key).copied();
        let dir = if existing.is_none() && file_type(st) == FileType::Directory {
            let fd = host::open_dir(Self::dir_of(parent)?, name).map_err(errno)?;
            let opened = rustix::fs::fstat(&fd).map_err(errno)?;
            if key_of(&opened) != key {
                return Err(linux::ESTALE);
            }
            Some(fd)
        } else {
            None
        };
        let mut table = lock(&self.table);
        let id = if let Some(&id) = table.by_key.get(&key) {
            if let Some(entry) = table.nodes.get_mut(&id) {
                entry.1 += 1;
            }
            id
        } else {
            let id = table.next;
            table.next += 1;
            let node = Arc::new(Node {
                key,
                dir,
                loc: Mutex::new(None),
                trusted: Mutex::new(None),
            });
            table.by_key.insert(key, id);
            table.nodes.insert(id, (node, 1));
            id
        };
        let name = name.to_owned();
        table.negative.remove(&(parent_id, name.clone()));
        // The guest's entry for this name is replaced by the one answered now.
        table.former.remove(&(parent_id, name.clone()));
        if let Some((node, _)) = table.nodes.get(&id) {
            let node = Arc::clone(node);
            let now = Instant::now();
            let timeout = self.entry_timeout(st);
            let trusted = lock(&node.trusted).replace(now + timeout);
            let old = lock(&node.loc).replace((parent_id, name.clone()));
            if let Some(old) = old
                && old != (parent_id, name.clone())
            {
                if table.children.get(&old) == Some(&id) {
                    table.children.remove(&old);
                }
                if self.config.profile.validated_cache
                    && let Some(until) = trusted.filter(|until| *until > now)
                {
                    table.keep_former(old, key, until, now);
                }
            }
            if timeout.is_zero() {
                *lock(&node.trusted) = None;
            }
        }
        table.children.insert((parent_id, name), id);
        Ok(id)
    }

    /// How long the guest may trust the attributes `st`.
    fn attr_timeout(&self, st: &Stat) -> Duration {
        if file_type(st) == FileType::Directory {
            self.config.profile.dir_attr_timeout
        } else {
            self.config.profile.attr_timeout
        }
    }

    /// How long the guest may trust the name of `st`. Under the validated cache a file with
    /// several names is asked for every time, as in `validated`: the host location of its node
    /// follows the name looked up last, so only that name could notice a replacement.
    fn entry_timeout(&self, st: &Stat) -> Duration {
        let p = &self.config.profile;
        if p.validated_cache && file_type(st) != FileType::Directory && self.attr(st).nlink > 1 {
            Duration::ZERO
        } else {
            p.entry_timeout
        }
    }

    /// Whether every earlier name of the file `node` that the guest may still trust (see
    /// [`Table::former`]) still leads to it. A file that got its second name after the guest
    /// looked up the first is the case: the guest may walk the first name without asking,
    /// while the node is checked at its newer location only. If another file is behind the
    /// first name by now, the node answers `ESTALE` and the guest looks its path up again,
    /// which settles it for the first name. Through the other, still correct name the retry
    /// fails too until the guest's entry for the first has expired (at most the entry
    /// timeout): an error for that long, rather than the old file under the replaced name.
    fn former_names_hold(&self, node: &Node) -> bool {
        let names: Vec<(Arc<Node>, OsString)> = {
            let table = lock(&self.table);
            if table.former.is_empty() {
                return true;
            }
            let Some(names) = table.former_of.get(&node.key) else {
                return true;
            };
            let now = Instant::now();
            names
                .iter()
                .filter(|name| {
                    table
                        .former
                        .get(*name)
                        .is_some_and(|(key, until)| *key == node.key && *until > now)
                })
                // Without the directory's node the guest has no entry in it either.
                .filter_map(|(parent, name)| {
                    let (parent, _) = table.nodes.get(parent)?;
                    Some((Arc::clone(parent), name.clone()))
                })
                .collect()
        };
        names.iter().all(|(parent, name)| {
            let Ok(dir) = Self::dir_of(parent) else {
                return true;
            };
            match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => key_of(&st) == node.key,
                // Moved away (an old path for the same file, as any cached name), or
                // unreadable: nothing else is behind the name.
                Err(_) => true,
            }
        })
    }

    fn entry(&self, id: u64, st: &Stat) -> Vec<u8> {
        let mut out = Out::with_capacity(128);
        abi::entry_out(
            &mut out,
            id,
            0,
            self.entry_timeout(st),
            self.attr_timeout(st),
            &self.attr(st),
        );
        out.bytes
    }

    fn lookup(&self, parent_id: u64, name: &OsStr) -> Reply {
        let parent = self.node(parent_id)?;
        match rustix::fs::statat(Self::dir_of(&parent)?, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let id = self.remember(&parent, parent_id, name, &st)?;
                Ok(self.entry(id, &st))
            }
            Err(Errno::NOENT) => match self.config.profile.negative_timeout {
                Some(timeout) => {
                    let mut table = lock(&self.table);
                    table.former.remove(&(parent_id, name.to_owned()));
                    table
                        .negative
                        .insert((parent_id, name.to_owned()), Instant::now() + timeout);
                    drop(table);
                    let mut out = Out::with_capacity(128);
                    abi::entry_out(&mut out, 0, 0, timeout, Duration::ZERO, &Attr::default());
                    Ok(out.bytes)
                }
                None => Err(linux::ENOENT),
            },
            Err(error) => Err(errno(error)),
        }
    }

    fn forget(&self, id: u64, nlookup: u64) {
        if id == ROOT_ID {
            return;
        }
        let mut table = lock(&self.table);
        let Some(entry) = table.nodes.get_mut(&id) else {
            return;
        };
        entry.1 = entry.1.saturating_sub(nlookup);
        if entry.1 > 0 {
            return;
        }
        let Some((node, _)) = table.nodes.remove(&id) else {
            return;
        };
        if let Some(cache) = self.cache() {
            cache.forget(id);
        }
        if table.by_key.get(&node.key) == Some(&id) {
            table.by_key.remove(&node.key);
        }
        if let Some(loc) = lock(&node.loc).take()
            && table.children.get(&loc) == Some(&id)
        {
            table.children.remove(&loc);
        }
    }

    fn handle_of(&self, fh: u64) -> Result<Arc<Handle>, i32> {
        lock(&self.handles)
            .get(&fh)
            .map(Arc::clone)
            .ok_or(linux::EBADF)
    }

    fn file_of(&self, fh: u64) -> Result<Arc<Handle>, i32> {
        let handle = self.handle_of(fh)?;
        match *handle {
            Handle::File { .. } => Ok(handle),
            Handle::Dir { .. } => Err(linux::EISDIR),
        }
    }

    fn getattr(&self, id: u64, fh: Option<u64>) -> Reply {
        let st = match fh.map(|fh| self.handle_of(fh)) {
            Some(Ok(handle)) => match &*handle {
                Handle::File { file, .. } => rustix::fs::fstat(file).map_err(errno)?,
                Handle::Dir { .. } => self.stat_node(&*self.node(id)?)?,
            },
            _ => self.stat_node(&*self.node(id)?)?,
        };
        let mut out = Out::with_capacity(104);
        abi::attr_out(&mut out, self.attr_timeout(&st), &self.attr(&st));
        Ok(out.bytes)
    }

    #[allow(clippy::too_many_lines, reason = "one step per SETATTR field")]
    fn setattr(&self, id: u64, set: &abi::SetAttr) -> Reply {
        let node = self.node(id)?;
        let handle = if set.valid & fattr::FH == 0 {
            None
        } else {
            match self.handle_of(set.fh) {
                Ok(handle) => match &*handle {
                    Handle::File { .. } => Some(handle),
                    Handle::Dir { .. } => None,
                },
                Err(_) => None,
            }
        };
        let file = handle.as_deref().and_then(|h| match h {
            Handle::File { file, .. } => Some(file),
            Handle::Dir { .. } => None,
        });
        let location = if node.dir.is_none() {
            Some(self.location(&node)?)
        } else {
            None
        };
        let before = self.stat_node(&node)?;

        if set.valid & (fattr::UID | fattr::GID) != 0 {
            let uid_ok = set.valid & fattr::UID == 0 || set.uid == self.config.uid;
            let gid_ok = set.valid & fattr::GID == 0 || set.gid == self.config.gid;
            if !(uid_ok && gid_ok) {
                return Err(linux::EPERM);
            }
        }
        if set.valid & fattr::SIZE != 0 {
            if let Some(cache) = self.cache() {
                cache.written(id);
            }
            if file_type(&before) != FileType::RegularFile {
                return Err(if file_type(&before) == FileType::Directory {
                    linux::EISDIR
                } else {
                    linux::EINVAL
                });
            }
            if let Some(file) = file {
                rustix::fs::ftruncate(file, set.size).map_err(errno)?;
            } else {
                let (parent, name) = location.clone().ok_or(linux::EISDIR)?;
                let fd = host::open_file(Self::dir_of(&parent)?, &name, OFlags::WRONLY, 0)
                    .map_err(errno)?;
                let st = rustix::fs::fstat(&fd).map_err(errno)?;
                if key_of(&st) != node.key {
                    return Err(linux::ESTALE);
                }
                rustix::fs::ftruncate(&fd, set.size).map_err(errno)?;
            }
        }
        let mut mode = None;
        if set.valid & fattr::MODE != 0 {
            mode = Some(set.mode & 0o7777);
        }
        if set.valid & fattr::KILL_SUIDGID != 0 {
            let current = mode.unwrap_or(mode_of(&before) & 0o7777);
            let killed = kill_suidgid(current);
            if killed != current {
                mode = Some(killed);
            }
        }
        if let Some(mode) = mode {
            if let Some(file) = file {
                host::fchmod(file, mode).map_err(errno)?;
            } else if let Some((parent, name)) = &location {
                host::chmod_nofollow(Self::dir_of(parent)?, name, mode).map_err(errno)?;
            } else {
                host::fchmod(Self::dir_of(&node)?, mode).map_err(errno)?;
            }
        }
        if set.valid & (fattr::ATIME | fattr::MTIME | fattr::ATIME_NOW | fattr::MTIME_NOW) != 0 {
            let time = |given: u32, now: u32, (sec, nsec): (i64, u32)| {
                if set.valid & now != 0 {
                    Timespec {
                        tv_sec: 0,
                        tv_nsec: rustix::fs::UTIME_NOW,
                    }
                } else if set.valid & given != 0 {
                    Timespec {
                        tv_sec: sec,
                        tv_nsec: i64::from(nsec),
                    }
                } else {
                    Timespec {
                        tv_sec: 0,
                        tv_nsec: rustix::fs::UTIME_OMIT,
                    }
                }
            };
            let times = Timestamps {
                last_access: time(fattr::ATIME, fattr::ATIME_NOW, set.atime),
                last_modification: time(fattr::MTIME, fattr::MTIME_NOW, set.mtime),
            };
            if let Some(file) = file {
                rustix::fs::futimens(file, &times).map_err(errno)?;
            } else if let Some((parent, name)) = &location {
                rustix::fs::utimensat(
                    Self::dir_of(parent)?,
                    name,
                    &times,
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .map_err(errno)?;
            } else {
                rustix::fs::futimens(Self::dir_of(&node)?, &times).map_err(errno)?;
            }
        }
        let st = match file {
            Some(file) => rustix::fs::fstat(file).map_err(errno)?,
            None => self.stat_node(&node)?,
        };
        let mut out = Out::with_capacity(104);
        abi::attr_out(&mut out, self.attr_timeout(&st), &self.attr(&st));
        Ok(out.bytes)
    }

    fn readlink(&self, id: u64) -> Reply {
        let node = self.node(id)?;
        let (parent, name) = self.location(&node)?;
        let target =
            rustix::fs::readlinkat(Self::dir_of(&parent)?, &name, Vec::new()).map_err(errno)?;
        Ok(target.into_bytes())
    }

    /// Looks up `name` after creating it and returns the entry reply.
    fn created(&self, parent: &Node, parent_id: u64, name: &OsStr) -> Reply {
        let st = rustix::fs::statat(Self::dir_of(parent)?, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(errno)?;
        let id = self.remember(parent, parent_id, name, &st)?;
        Ok(self.entry(id, &st))
    }

    fn symlink(&self, parent_id: u64, name: &OsStr, target: &[u8]) -> Reply {
        let parent = self.node(parent_id)?;
        rustix::fs::symlinkat(OsStr::from_bytes(target), Self::dir_of(&parent)?, name)
            .map_err(errno)?;
        self.created(&parent, parent_id, name)
    }

    fn mknod(&self, parent_id: u64, name: &OsStr, mode: u32, _rdev: u32) -> Reply {
        let parent = self.node(parent_id)?;
        let dir = Self::dir_of(&parent)?;
        let perm = mode & 0o7777;
        match mode & 0o170_000 {
            0o100_000 | 0 => {
                let fd = host::open_file(
                    dir,
                    name,
                    OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                    perm,
                )
                .map_err(errno)?;
                fix_mode(&fd, perm)?;
            }
            0o010_000 => {
                host::mkfifo(dir, name, perm).map_err(errno)?;
            }
            // Device nodes and sockets are not created on the host.
            _ => return Err(linux::EPERM),
        }
        self.created(&parent, parent_id, name)
    }

    fn mkdir(&self, parent_id: u64, name: &OsStr, mode: u32) -> Reply {
        let parent = self.node(parent_id)?;
        let dir = Self::dir_of(&parent)?;
        let perm = mode & 0o7777;
        rustix::fs::mkdirat(dir, name, Mode::from_bits_truncate(mode_raw(perm))).map_err(errno)?;
        let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        // The server's umask may have removed bits the guest asked for.
        if mode_of(&st) & 0o7777 != perm {
            host::chmod_nofollow(dir, name, perm).map_err(errno)?;
        }
        self.created(&parent, parent_id, name)
    }

    fn remove(&self, parent_id: u64, name: &OsStr, dir: bool) -> Reply {
        let parent = self.node(parent_id)?;
        let flags = if dir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        rustix::fs::unlinkat(Self::dir_of(&parent)?, name, flags).map_err(errno)?;
        let mut table = lock(&self.table);
        table.former.remove(&(parent_id, name.to_owned()));
        if let Some(child) = table.children.remove(&(parent_id, name.to_owned()))
            && let Some((node, _)) = table.nodes.get(&child)
        {
            let node = Arc::clone(node);
            let mut loc = lock(&node.loc);
            if loc
                .as_ref()
                .is_some_and(|(p, n)| *p == parent_id && n == name)
            {
                *loc = None;
            }
        }
        Ok(Vec::new())
    }

    fn rename(
        &self,
        old_parent: u64,
        old: &OsStr,
        new_parent: u64,
        new: &OsStr,
        flags: u32,
    ) -> Reply {
        let from = self.node(old_parent)?;
        let to = self.node(new_parent)?;
        let mut host_flags = rustix::fs::RenameFlags::empty();
        if flags & abi::RENAME_NOREPLACE != 0 {
            host_flags |= rustix::fs::RenameFlags::NOREPLACE;
        }
        if flags & abi::RENAME_EXCHANGE != 0 {
            host_flags |= rustix::fs::RenameFlags::EXCHANGE;
        }
        if flags & !(abi::RENAME_NOREPLACE | abi::RENAME_EXCHANGE) != 0 {
            return Err(linux::EINVAL);
        }
        if host_flags.is_empty() {
            rustix::fs::renameat(Self::dir_of(&from)?, old, Self::dir_of(&to)?, new)
        } else {
            rustix::fs::renameat_with(
                Self::dir_of(&from)?,
                old,
                Self::dir_of(&to)?,
                new,
                host_flags,
            )
        }
        .map_err(errno)?;
        let mut table = lock(&self.table);
        let old_key = (old_parent, old.to_owned());
        let new_key = (new_parent, new.to_owned());
        // The guest moved its own entries along.
        table.former.remove(&old_key);
        table.former.remove(&new_key);
        let moved = table.children.remove(&old_key);
        let replaced = table.children.remove(&new_key);
        let relocate = |table: &mut Table, id: Option<u64>, to: &(u64, OsString)| {
            let Some(id) = id else { return };
            if let Some((node, _)) = table.nodes.get(&id) {
                *lock(&node.loc) = Some(to.clone());
                table.children.insert(to.clone(), id);
            }
        };
        relocate(&mut table, moved, &new_key);
        if flags & abi::RENAME_EXCHANGE != 0 {
            relocate(&mut table, replaced, &old_key);
        } else if let Some(id) = replaced
            && let Some((node, _)) = table.nodes.get(&id)
        {
            *lock(&node.loc) = None;
        }
        table.negative.remove(&new_key);
        Ok(Vec::new())
    }

    fn link(&self, old_id: u64, new_parent: u64, name: &OsStr) -> Reply {
        let node = self.node(old_id)?;
        if node.dir.is_some() {
            return Err(linux::EPERM);
        }
        let (old_parent, old_name) = self.location(&node)?;
        let parent = self.node(new_parent)?;
        rustix::fs::linkat(
            Self::dir_of(&old_parent)?,
            &old_name,
            Self::dir_of(&parent)?,
            name,
            AtFlags::empty(),
        )
        .map_err(errno)?;
        self.created(&parent, new_parent, name)
    }

    /// The page cache bookkeeping, only under [`Profile::validated_cache`].
    fn cache(&self) -> Option<&Cache> {
        self.config.profile.validated_cache.then_some(&self.cache)
    }

    /// The version of the open host file `key`: `None` without a generation source, or if the
    /// host has none for the file right now.
    fn stamp(&self, file: &File, (dev, ino): Key) -> Option<Stamp> {
        let generation = self.config.generations.as_ref()?.generation(file)?;
        Some((dev, ino, generation))
    }

    fn open_reply(&self, fh: u64, keep: bool) -> Vec<u8> {
        let flags = if self.config.profile.keep_cache || keep {
            fopen::KEEP_CACHE
        } else {
            0
        };
        Self::open_reply_with(fh, flags)
    }

    fn open_reply_with(fh: u64, flags: u32) -> Vec<u8> {
        let mut out = Out::with_capacity(16);
        out.u64(fh).u32(flags).u32(0);
        out.bytes
    }

    /// Whether a `CREATE` that made a new file and opened it with `host_flags` answers with
    /// `FOPEN_DIRECT_IO` (module docs, "Writing new files"). Only for write-only handles (no
    /// reads, no `mmap` through them), only with `HANDLE_KILLPRIV_V2` (the server, not the
    /// guest, clears setuid/setgid on writes) and only where written pages would not outlive
    /// the open anyway: not with the write-back cache, and not with `keep_cache`, whose
    /// profile could reuse pages the writer left in the guest.
    fn direct_new_writes(&self, host_flags: OFlags) -> bool {
        host_flags & (OFlags::WRONLY | OFlags::RDWR) == OFlags::WRONLY
            && self.negotiated(init::HANDLE_KILLPRIV_V2)
            && !self.negotiated(init::WRITEBACK_CACHE)
            && !self.config.profile.keep_cache
    }

    fn insert_handle(&self, handle: Handle) -> u64 {
        let fh = self.next_handle.fetch_add(1, Ordering::SeqCst);
        lock(&self.handles).insert(fh, Arc::new(handle));
        fh
    }

    fn open(&self, id: u64, flags: u32, open_flags: u32) -> Reply {
        let node = self.node(id)?;
        if node.dir.is_some() {
            return Err(linux::EISDIR);
        }
        let host_flags = host::open_flags(flags, self.negotiated(init::WRITEBACK_CACHE));
        if self.config.read_only
            && host_flags.intersects(OFlags::WRONLY | OFlags::RDWR | OFlags::TRUNC)
        {
            return Err(linux::EROFS);
        }
        let (parent, name) = self.location(&node)?;
        // A host editor may have atomically replaced the path after LOOKUP. Never let
        // openat truncate the replacement before we have verified the opened inode.
        let fd = host::open_file(
            Self::dir_of(&parent)?,
            &name,
            host_flags & !(OFlags::CREATE | OFlags::EXCL | OFlags::TRUNC),
            0,
        )
        .map_err(errno)?;
        let st = rustix::fs::fstat(&fd).map_err(errno)?;
        if file_type(&st) != FileType::RegularFile {
            return Err(linux::ENXIO);
        }
        if key_of(&st) != node.key {
            return Err(linux::ESTALE);
        }
        if host::has_trunc(flags) {
            rustix::fs::ftruncate(&fd, 0).map_err(errno)?;
            if open_flags & abi::OPEN_KILL_SUIDGID != 0 {
                let mode = mode_of(&st) & 0o7777;
                if kill_suidgid(mode) != mode {
                    host::fchmod(&fd, kill_suidgid(mode)).map_err(errno)?;
                }
            }
        }
        let file = File::from(fd);
        let stamp = self.cache().and_then(|_| self.stamp(&file, node.key));
        let fh = self.insert_handle(Handle::File {
            file,
            node: id,
            key: node.key,
        });
        // Only read-only opens may keep pages. A writable one drops them and anything known,
        // so the next open reads again after whatever it wrote.
        let keep = self.cache().is_some_and(|cache| {
            if host_flags.intersects(OFlags::WRONLY | OFlags::RDWR | OFlags::TRUNC) {
                cache.written(id);
                false
            } else {
                cache.open(id, fh, stamp)
            }
        });
        Ok(self.open_reply(fh, keep))
    }

    fn create(
        &self,
        parent_id: u64,
        name: &OsStr,
        flags: u32,
        mode: u32,
        _open_flags: u32,
    ) -> Reply {
        let parent = self.node(parent_id)?;
        let dir = Self::dir_of(&parent)?;
        let perm = mode & 0o7777;
        let host_flags = host::open_flags(flags, self.negotiated(init::WRITEBACK_CACHE));
        let (fd, created) =
            match host::open_file(dir, name, host_flags | OFlags::CREATE | OFlags::EXCL, perm) {
                Ok(fd) => (fd, true),
                Err(Errno::EXIST) if !host::has_excl(flags) => (
                    host::open_file(dir, name, host_flags & !(OFlags::CREATE | OFlags::EXCL), 0)
                        .map_err(errno)?,
                    false,
                ),
                Err(error) => return Err(errno(error)),
            };
        let st = rustix::fs::fstat(&fd).map_err(errno)?;
        if file_type(&st) != FileType::RegularFile {
            return Err(linux::ENXIO);
        }
        let st = if created && mode_of(&st) & 0o7777 != perm {
            host::fchmod(&fd, perm).map_err(errno)?;
            rustix::fs::fstat(&fd).map_err(errno)?
        } else {
            st
        };
        let id = self.remember(&parent, parent_id, name, &st)?;
        // Never kept: a new file, or one opened for writing.
        if let Some(cache) = self.cache() {
            cache.written(id);
        }
        let fh = self.insert_handle(Handle::File {
            file: File::from(fd),
            node: id,
            key: key_of(&st),
        });
        let mut body = self.entry(id, &st);
        body.extend_from_slice(&if created && self.direct_new_writes(host_flags) {
            Self::open_reply_with(fh, fopen::DIRECT_IO)
        } else {
            self.open_reply(fh, false)
        });
        Ok(body)
    }

    fn read(&self, fh: u64, offset: u64, size: u32) -> Reply {
        let mut data = Vec::new();
        self.read_node(fh, offset, size, &mut data)?;
        Ok(data)
    }

    /// A `READ` with a backing: a [`abi::ReadHint`] with the digest of the bytes read (the
    /// relay delivers its own bytes only if they match), or the reply with the data if the read
    /// is short or the file has no path in the share.
    fn read_or_hint(&self, unique: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        thread_local! {
            /// The bytes of a hinted `READ` only feed the digest: one buffer per worker, not
            /// an allocation (zeroed, page-faulted) per `READ`.
            static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        SCRATCH.with_borrow_mut(|data| self.read_or_hint_with(unique, fh, offset, size, data))
    }

    fn read_or_hint_with(
        &self,
        unique: u64,
        fh: u64,
        offset: u64,
        size: u32,
        data: &mut Vec<u8>,
    ) -> Result<Vec<u8>, i32> {
        let node = self.read_node(fh, offset, size, data)?;
        let data = &data[..];
        if data.len() < MIN_HINT_LEN {
            return Ok(abi::reply(unique, 0, data));
        }
        let Some((path, identity)) = self.hint_target(fh, node) else {
            return Ok(abi::reply(unique, 0, data));
        };
        let seed = mix(self
            .backing
            .secret
            .wrapping_add(self.backing.seeds.fetch_add(1, Ordering::Relaxed)));
        Ok(abi::ReadHint {
            unique,
            fh,
            offset,
            requested: size,
            len: u32::try_from(data.len()).map_err(|_| linux::EIO)?,
            seed,
            digest: abi::digest(seed, data),
            identity,
            path: &path,
        }
        .encode())
    }

    /// Where the relay finds the file of handle `fh` (opened as `node`) and what it must look
    /// like there: its path in the share and the attributes of the handle's descriptor, read
    /// after the data. `None` (no hint) unless the file is regular and every component of the
    /// path, looked up now without following symbolic links, is the very node the server
    /// knows: a file renamed, replaced, unlinked or reached through a changed directory is
    /// never hinted, whatever the relay's view of the share.
    fn hint_target(&self, fh: u64, node: u64) -> Option<(Vec<u8>, abi::Identity)> {
        let handle = self.file_of(fh).ok()?;
        let Handle::File { file, key, .. } = &*handle else {
            return None;
        };
        let st = rustix::fs::fstat(file).ok()?;
        if file_type(&st) != FileType::RegularFile || key_of(&st) != *key {
            return None;
        }
        let attr = self.attr(&st);
        let identity = abi::Identity {
            size: attr.size,
            mtime: attr.mtime,
            ctime: attr.ctime,
        };
        let path = self.share_path(node, *key)?;
        Some((path, identity))
    }

    /// The path of `node` relative to the share's root, as the guest's backing mount names it,
    /// if each of its components still names its node on the host (the last one `key`);
    /// `None` for the root, an unlinked or moved node, or a path too long for a hint.
    fn share_path(&self, node: u64, key: Key) -> Option<Vec<u8>> {
        let mut names = Vec::new();
        let mut id = node;
        let mut length = 0;
        while id != ROOT_ID {
            let this = self.node(id).ok()?;
            let (parent, name) = lock(&this.loc).clone()?;
            let st = rustix::fs::statat(
                Self::dir_of(&*self.node(parent).ok()?).ok()?,
                &name,
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .ok()?;
            let expected = if id == node { key } else { this.key };
            if key_of(&st) != expected || (id != node && this.dir.is_none()) {
                return None;
            }
            length += name.len() + 1;
            if length > abi::MAX_HINT_PATH + 1 || names.len() > abi::MAX_HINT_PATH {
                return None;
            }
            names.push(name);
            id = parent;
        }
        let mut path = Vec::with_capacity(length);
        for name in names.iter().rev() {
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name.as_bytes());
        }
        abi::valid_hint_path(&path).then_some(path)
    }

    /// The bytes of a `READ` and the node the handle belongs to.
    /// Reads into `buf` (resized to the bytes read); returns the node of the handle.
    fn read_node(&self, fh: u64, offset: u64, size: u32, buf: &mut Vec<u8>) -> Result<u64, i32> {
        let handle = self.file_of(fh)?;
        let Handle::File { file, node, key } = &*handle else {
            return Err(linux::EISDIR);
        };
        let cache = self.cache();
        let before = cache.and_then(|_| self.stamp(file, *key));
        let size = size.min(self.config.profile.max_write.max(4096));
        // Only grows: a reused buffer is not zeroed again.
        if buf.len() < size as usize {
            buf.resize(size as usize, 0);
        }
        let want = size as usize;
        let mut done = 0;
        while done < want {
            match file.read_at(&mut buf[done..want], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(errno(host::errno_of(&e))),
            }
        }
        buf.truncate(done);
        if let Some(cache) = cache {
            cache.read(*node, fh, before, self.stamp(file, *key));
        }
        Ok(*node)
    }

    fn write(&self, fh: u64, offset: u64, write_flags: u32, data: &[u8]) -> Reply {
        let handle = self.file_of(fh)?;
        let Handle::File { file, node, .. } = &*handle else {
            return Err(linux::EISDIR);
        };
        // Before and after: an open racing this write must not be confirmed by either side.
        let cache = self.cache();
        if let Some(cache) = cache {
            cache.written(*node);
        }
        let written = file.write_all_at(data, offset);
        if let Some(cache) = cache {
            cache.written(*node);
        }
        written.map_err(|e| errno(host::errno_of(&e)))?;
        if write_flags & abi::WRITE_KILL_SUIDGID != 0 {
            let st = rustix::fs::fstat(file).map_err(errno)?;
            let mode = mode_of(&st) & 0o7777;
            if kill_suidgid(mode) != mode {
                host::fchmod(file, kill_suidgid(mode)).map_err(errno)?;
            }
        }
        let mut out = Out::with_capacity(8);
        out.u32(u32::try_from(data.len()).unwrap_or(u32::MAX))
            .u32(0);
        Ok(out.bytes)
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::unnecessary_cast,
        clippy::cast_lossless,
        reason = "statvfs field widths differ between platforms"
    )]
    fn statfs(&self) -> Reply {
        let root = self.node(ROOT_ID)?;
        let st = rustix::fs::fstatvfs(Self::dir_of(&root)?).map_err(errno)?;
        let mut out = Out::with_capacity(80);
        out.u64(st.f_blocks as u64)
            .u64(st.f_bfree as u64)
            .u64(st.f_bavail as u64)
            .u64(st.f_files as u64)
            .u64(st.f_ffree as u64)
            .u32(st.f_bsize as u32)
            .u32(255)
            .u32(st.f_frsize as u32)
            .u32(0);
        for _ in 0..6 {
            out.u32(0);
        }
        Ok(out.bytes)
    }

    fn fsync(&self, fh: u64, datasync: bool) -> Reply {
        let handle = self.file_of(fh)?;
        let Handle::File { file, .. } = &*handle else {
            return Err(linux::EISDIR);
        };
        if datasync {
            file.sync_data()
        } else {
            file.sync_all()
        }
        .map_err(|e| errno(host::errno_of(&e)))?;
        Ok(Vec::new())
    }

    fn opendir(&self, id: u64) -> Reply {
        let node = self.node(id)?;
        Self::dir_of(&node)?;
        let fh = self.insert_handle(Handle::Dir {
            node: id,
            entries: Mutex::new(None),
        });
        let mut out = Out::with_capacity(16);
        let flags = if self.config.profile.keep_cache {
            fopen::KEEP_CACHE | fopen::CACHE_DIR
        } else {
            0
        };
        out.u64(fh).u32(flags).u32(0);
        Ok(out.bytes)
    }

    fn read_entries(dir: BorrowedFd<'_>) -> Result<Vec<DirEntry>, i32> {
        let fd = host::reopen_dir(dir).map_err(errno)?;
        let mut reader = rustix::fs::Dir::new(fd).map_err(errno)?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.read() {
            let entry = entry.map_err(errno)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes()).to_owned();
            let kind = match entry.file_type() {
                FileType::Fifo => 1,
                FileType::CharacterDevice => 2,
                FileType::Directory => 4,
                FileType::BlockDevice => 6,
                FileType::RegularFile => 8,
                FileType::Symlink => 10,
                FileType::Socket => 12,
                FileType::Unknown => 0,
            };
            entries.push(DirEntry {
                name,
                ino: entry.ino(),
                kind,
            });
        }
        Ok(entries)
    }

    fn readdir(&self, fh: u64, offset: u64, size: u32, plus: bool) -> Reply {
        let handle = self.handle_of(fh)?;
        let Handle::Dir { node, entries } = &*handle else {
            return Err(linux::ENOTDIR);
        };
        let dir_node = self.node(*node)?;
        let dir = Self::dir_of(&dir_node)?;
        let mut cached = lock(entries);
        if offset == 0 || cached.is_none() {
            *cached = Some(Self::read_entries(dir)?);
        }
        let list = cached.as_ref().map_or(&[][..], Vec::as_slice);
        // As for READ, the guest-provided byte count is not an allocation limit.
        let size = size.min(self.config.profile.max_write.max(4096));
        let mut out = Out::with_capacity(size as usize);
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, entry) in list.iter().enumerate().skip(start) {
            let name = entry.name.as_bytes();
            let dirent_len = (24 + name.len()).next_multiple_of(8);
            let len = dirent_len + if plus { 128 } else { 0 };
            if out.bytes.len() + len > size as usize {
                break;
            }
            let next = index as u64 + 1;
            let mut ino = entry.ino;
            let mut kind = entry.kind;
            if plus {
                let special = name == b"." || name == b"..";
                let found = if special {
                    None
                } else {
                    rustix::fs::statat(dir, &entry.name, AtFlags::SYMLINK_NOFOLLOW).ok()
                };
                match found.and_then(|st| {
                    self.remember(&dir_node, *node, &entry.name, &st)
                        .ok()
                        .map(|id| (id, st))
                }) {
                    Some((id, st)) => {
                        let attr = self.attr(&st);
                        ino = attr.ino;
                        kind = attr.dirent_type();
                        let valid = self.attr_timeout(&st);
                        abi::entry_out(&mut out, id, 0, self.entry_timeout(&st), valid, &attr);
                    }
                    None => {
                        abi::entry_out(
                            &mut out,
                            0,
                            0,
                            Duration::ZERO,
                            Duration::ZERO,
                            &Attr::default(),
                        );
                    }
                }
            }
            out.u64(ino)
                .u64(next)
                .u32(u32::try_from(name.len()).unwrap_or(0))
                .u32(kind)
                .raw(name)
                .pad8();
        }
        Ok(out.bytes)
    }

    /// The path for xattr calls on `node`: the directory itself, or parent and name.
    fn xattr_target(&self, id: u64) -> Result<Vec<u8>, i32> {
        let node = self.node(id)?;
        if let Some(dir) = &node.dir {
            return host::xattr_path(dir.as_fd(), None).map_err(errno);
        }
        let (parent, name) = self.location(&node)?;
        host::xattr_path(Self::dir_of(&parent)?, Some(&name)).map_err(errno)
    }

    fn getxattr(&self, id: u64, name: &[u8], size: u32) -> Reply {
        // Only the `user.` namespace lives on the host; the guest's `security.`, `trusted.` and
        // `system.` attributes do not exist there.
        if !name.starts_with(b"user.") {
            return Err(linux::ENODATA);
        }
        let path = self.xattr_target(id)?;
        let path = OsStr::from_bytes(&path);
        let name = OsStr::from_bytes(name);
        if size == 0 {
            let len = rustix::fs::lgetxattr_query(path, name).map_err(errno)?;
            let mut out = Out::with_capacity(8);
            out.u32(u32::try_from(len).unwrap_or(u32::MAX)).u32(0);
            return Ok(out.bytes);
        }
        let mut buf = vec![0; size as usize];
        let len = rustix::fs::lgetxattr(path, name, &mut buf[..]).map_err(errno)?;
        buf.truncate(len);
        Ok(buf)
    }

    fn listxattr(&self, id: u64, size: u32) -> Reply {
        let path = self.xattr_target(id)?;
        let path = OsStr::from_bytes(&path);
        let len = rustix::fs::llistxattr_query(path).map_err(errno)?;
        let mut buf = vec![0; len];
        let len = rustix::fs::llistxattr(path, &mut buf[..]).map_err(errno)?;
        buf.truncate(len);
        let names: Vec<u8> = buf
            .split(|&b| b == 0)
            .filter(|n| n.starts_with(b"user."))
            .flat_map(|n| n.iter().copied().chain(std::iter::once(0)))
            .collect();
        if size == 0 {
            let mut out = Out::with_capacity(8);
            out.u32(u32::try_from(names.len()).unwrap_or(u32::MAX))
                .u32(0);
            return Ok(out.bytes);
        }
        if names.len() > size as usize {
            return Err(linux::ERANGE);
        }
        Ok(names)
    }

    fn setxattr(&self, id: u64, name: &[u8], value: &[u8], flags: u32) -> Reply {
        if !name.starts_with(b"user.") {
            return Err(linux::EOPNOTSUPP);
        }
        // Linux XATTR_CREATE = 1, XATTR_REPLACE = 2.
        let mut host_flags = rustix::fs::XattrFlags::empty();
        if flags & 1 != 0 {
            host_flags |= rustix::fs::XattrFlags::CREATE;
        }
        if flags & 2 != 0 {
            host_flags |= rustix::fs::XattrFlags::REPLACE;
        }
        let path = self.xattr_target(id)?;
        rustix::fs::lsetxattr(
            OsStr::from_bytes(&path),
            OsStr::from_bytes(name),
            value,
            host_flags,
        )
        .map_err(errno)?;
        Ok(Vec::new())
    }

    fn removexattr(&self, id: u64, name: &[u8]) -> Reply {
        if !name.starts_with(b"user.") {
            return Err(linux::ENODATA);
        }
        let path = self.xattr_target(id)?;
        rustix::fs::lremovexattr(OsStr::from_bytes(&path), OsStr::from_bytes(name))
            .map_err(errno)?;
        Ok(Vec::new())
    }

    /// Pushes host changes into the guest's caches. `paths` are relative to the share root
    /// (as `FSEvents` reports them, mapped); each one, existing or not, is checked against what
    /// the guest may have cached. Returns the number of notifications sent.
    ///
    /// For each path: if the guest knows the name and it now names another file or nothing,
    /// the entry is dropped (`INVAL_ENTRY`); if the guest holds a negative entry for it, that
    /// is dropped; if the guest knows the inode, its attributes and pages are dropped
    /// (`INVAL_INODE`). A directory path also drops the negative entries the guest holds
    /// inside it and the entries of children that changed identity, so a coalesced report of
    /// the directory alone still reveals new files.
    ///
    /// Returns after the guest kernel has applied the notifications (a barrier through the
    /// relay on stream transports), so inotify events raised afterwards never race them.
    pub fn invalidate(&self, paths: &[impl AsRef<Path>]) -> usize {
        let Some(notifier) = self.notifier.get() else {
            return 0;
        };
        let mut sent = 0;
        let now = Instant::now();
        lock(&self.table).negative.retain(|_, until| *until > now);
        for path in paths {
            for message in self.invalidations(path.as_ref()) {
                if let Err(error) = notifier.notify(&message) {
                    tracing::debug!(%error, "cannot send an invalidation");
                    return sent;
                }
                sent += 1;
            }
        }
        if sent > 0
            && let Err(error) = notifier.barrier()
        {
            tracing::debug!(%error, "invalidations not confirmed");
        }
        sent
    }

    /// The notifications for one changed path.
    fn invalidations(&self, path: &Path) -> Vec<Vec<u8>> {
        let mut parent_id = ROOT_ID;
        let mut components = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(name) => components.push(name.to_owned()),
                Component::CurDir | Component::RootDir => {}
                // Never sent by the bridge; nothing to do for paths that leave the share.
                Component::ParentDir | Component::Prefix(_) => return Vec::new(),
            }
        }
        let mut messages = Vec::new();
        let Some((last, dirs)) = components.split_last() else {
            // The root itself: its attributes and listing.
            messages.push(inval_inode(ROOT_ID));
            messages.extend(self.invalidate_children(ROOT_ID));
            return messages;
        };
        for dir in dirs {
            let table = lock(&self.table);
            let Some(&id) = table.children.get(&(parent_id, dir.clone())) else {
                // Includes a negative entry for the directory: that is the one to drop.
                let negative = table.negative.contains_key(&(parent_id, dir.clone()));
                drop(table);
                if negative {
                    messages.push(inval_entry(parent_id, dir));
                }
                return messages;
            };
            parent_id = id;
        }
        let (child, negative, parent) = {
            let table = lock(&self.table);
            (
                table.children.get(&(parent_id, last.clone())).copied(),
                table.negative.contains_key(&(parent_id, last.clone())),
                table.nodes.get(&parent_id).map(|(n, _)| Arc::clone(n)),
            )
        };
        if negative {
            messages.push(inval_entry(parent_id, last));
        }
        let Some(child) = child else {
            if parent.is_some() {
                // The parent's listing changed.
                messages.push(inval_inode(parent_id));
            }
            return messages;
        };
        let Ok(node) = self.node(child) else {
            return messages;
        };
        let now = parent
            .as_ref()
            .and_then(|p| p.dir.as_ref())
            .and_then(|dir| rustix::fs::statat(dir, last, AtFlags::SYMLINK_NOFOLLOW).ok());
        match now {
            Some(st) if key_of(&st) == node.key => {
                messages.push(inval_inode(child));
                if node.dir.is_some() {
                    messages.extend(self.invalidate_children(child));
                }
            }
            _ => {
                // Gone or replaced: the name must be looked up again.
                messages.push(inval_entry(parent_id, last));
                messages.push(inval_inode(parent_id));
            }
        }
        messages
    }

    /// Drops negative entries in directory `id` and entries whose target changed identity.
    fn invalidate_children(&self, id: u64) -> Vec<Vec<u8>> {
        let (negative, known, dir) = {
            let table = lock(&self.table);
            let negative: Vec<OsString> = table
                .negative
                .keys()
                .filter(|(parent, _)| *parent == id)
                .map(|(_, name)| name.clone())
                .collect();
            let known: Vec<(OsString, Key)> = table
                .children
                .iter()
                .filter(|((parent, _), _)| *parent == id)
                .filter_map(|((_, name), child)| {
                    table.nodes.get(child).map(|(n, _)| (name.clone(), n.key))
                })
                .collect();
            (
                negative,
                known,
                table.nodes.get(&id).map(|(n, _)| Arc::clone(n)),
            )
        };
        let mut messages: Vec<Vec<u8>> =
            negative.iter().map(|name| inval_entry(id, name)).collect();
        if let Some(dir) = dir.as_ref().and_then(|d| d.dir.as_ref()) {
            for (name, key) in known {
                let same = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|st| key_of(&st) == key);
                if !same {
                    messages.push(inval_entry(id, &name));
                }
            }
        }
        messages
    }
}

/// `mode` without setuid, and without setgid if the group may execute (as the kernel does).
fn kill_suidgid(mode: u32) -> u32 {
    let mut mode = mode & !0o4000;
    if mode & 0o010 != 0 {
        mode &= !0o2000;
    }
    mode
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "permission bits fit every platform's mode type"
)]
fn mode_raw(mode: u32) -> rustix::fs::RawMode {
    (mode & 0o7777) as rustix::fs::RawMode
}

/// Sets the permission bits of a newly created file if the server's umask changed them.
fn fix_mode(fd: &OwnedFd, perm: u32) -> Result<(), i32> {
    let st = rustix::fs::fstat(fd).map_err(errno)?;
    if mode_of(&st) & 0o7777 != perm {
        host::fchmod(fd, perm).map_err(errno)?;
    }
    Ok(())
}

fn inval_inode(id: u64) -> Vec<u8> {
    let mut out = Out::with_capacity(24);
    // Offset 0, length 0: attributes and all cached pages.
    out.u64(id).i64(0).i64(0);
    abi::notification(abi::notify::INVAL_INODE, &out.bytes)
}

fn inval_entry(parent: u64, name: &OsStr) -> Vec<u8> {
    let name = name.as_bytes();
    let mut out = Out::with_capacity(16 + name.len() + 1);
    out.u64(parent)
        .u32(u32::try_from(name.len()).unwrap_or(0))
        .u32(0)
        .raw(name)
        .raw(&[0]);
    abi::notification(abi::notify::INVAL_ENTRY, &out.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncating_open_checks_identity_before_changing_a_file() {
        use std::fs;

        const WRITE_TRUNCATE: u32 = 0o1 | 0o1000;
        let root = std::env::temp_dir().join(format!("hafen-fuse-truncate-{}", std::process::id()));
        fs::create_dir(&root).expect("private test directory");
        let path = root.join("file");
        fs::write(&path, "original").expect("write file");
        let server = Server::new(&root, Config::default()).expect("server");
        let lookup = || {
            let reply = server.lookup(ROOT_ID, OsStr::new("file")).expect("lookup");
            u64::from_le_bytes(reply[..8].try_into().expect("node id"))
        };
        let stale = lookup();
        let replacement = root.join("new");
        fs::write(&replacement, "replacement").expect("replacement");
        fs::rename(replacement, &path).expect("atomic replace");
        assert_eq!(server.open(stale, WRITE_TRUNCATE, 0), Err(linux::ESTALE));
        assert_eq!(fs::read(&path).expect("intact"), b"replacement");
        server
            .open(lookup(), WRITE_TRUNCATE, 0)
            .expect("fresh handle");
        assert_eq!(fs::metadata(path).expect("metadata").len(), 0);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn create_answers_direct_io_only_for_new_write_only_files() {
        use std::fs;

        const WRONLY: u32 = 0o1;
        const RDWR: u32 = 0o2;
        let root = std::env::temp_dir().join(format!("hafen-fuse-create-{}", std::process::id()));
        fs::create_dir(&root).expect("private test directory");
        fs::write(root.join("existing"), "").expect("existing file");
        let all = u32::MAX;
        let open_flags = |profile: Profile, kernel: u32, name: &str, flags: u32| {
            let server = Server::new(
                &root,
                Config {
                    profile,
                    ..Config::default()
                },
            )
            .expect("server");
            server
                .init(abi::KERNEL_VERSION, abi::MAX_MINOR, 1 << 20, kernel)
                .expect("init");
            let reply = server
                .create(ROOT_ID, OsStr::new(name), flags, 0o644, 0)
                .expect("create");
            // fuse_entry_out (128 bytes), then fuse_open_out: fh, open_flags, padding.
            u32::from_ne_bytes(reply[136..140].try_into().expect("open flags"))
        };
        let lean = || Profile::lean();
        assert_eq!(open_flags(lean(), all, "a", WRONLY), fopen::DIRECT_IO);
        assert_eq!(
            open_flags(Profile::validated(), all, "b", WRONLY),
            fopen::DIRECT_IO
        );
        // Not for handles that read, files that existed, kernels without HANDLE_KILLPRIV_V2,
        // Apple's behavior, or profiles that keep pages across opens.
        assert_eq!(open_flags(lean(), all, "c", RDWR), 0);
        assert_eq!(open_flags(lean(), all, "existing", WRONLY), 0);
        let no_killpriv = all & !init::HANDLE_KILLPRIV_V2;
        assert_eq!(open_flags(lean(), no_killpriv, "d", WRONLY), 0);
        assert_eq!(open_flags(Profile::apple(), all, "e", WRONLY), 0);
        assert_eq!(
            open_flags(Profile::notified(), all, "f", WRONLY),
            fopen::KEEP_CACHE
        );
        let writeback = Profile::named("lean+writeback").expect("profile");
        assert_eq!(open_flags(writeback, all, "g", WRONLY), 0);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn kill_suidgid_follows_the_kernel() {
        assert_eq!(kill_suidgid(0o4755), 0o755);
        assert_eq!(kill_suidgid(0o2755), 0o755, "group-executable: setgid goes");
        assert_eq!(kill_suidgid(0o2745), 0o2745, "mandatory-locking bit stays");
        assert_eq!(kill_suidgid(0o644), 0o644);
    }

    #[test]
    fn profiles_by_name() {
        assert_eq!(Profile::named("apple"), Some(Profile::apple()));
        let wb = Profile::named("lean+writeback").expect("profile");
        assert!(wb.writeback_cache);
        assert!(!Profile::lean().writeback_cache);
        assert!(!Profile::notified().writeback_cache);
        assert_eq!(Profile::named("fast"), None);
    }

    #[test]
    fn only_the_validated_profile_validates_and_caches_no_names() {
        let v = Profile::named("validated").expect("profile");
        assert_eq!(v, Profile::validated());
        assert!(v.validated_cache && !v.keep_cache && !v.writeback_cache);
        assert_eq!(
            (v.entry_timeout, v.attr_timeout),
            (Duration::ZERO, Duration::ZERO)
        );
        assert_eq!(v.negative_timeout, None);
        assert_eq!(Profile::named("validated+writeback"), None);
        for other in [Profile::apple(), Profile::lean(), Profile::notified()] {
            assert!(!other.validated_cache);
        }
        // With cached names, a file's attributes still are not.
        let names = Profile::named("validated+names").expect("profile");
        assert_eq!(names, Profile::validated_names());
        assert!(names.validated_cache && !names.relay_names);
        assert_eq!(names.attr_timeout, Duration::ZERO);
        assert_eq!(
            (
                names.entry_timeout,
                names.dir_attr_timeout,
                names.negative_timeout
            ),
            (
                Duration::from_secs(1),
                Duration::from_secs(1),
                Some(Duration::from_secs(1))
            )
        );
        // The relay answers names only for profiles that cache them, and on request.
        for name in ["lean+relay", "validated+names+relay", "notified+relay"] {
            assert!(Profile::named(name).expect(name).relay_names, "{name}");
        }
        let relayed = Profile::named("validated+relay+names").expect("any order");
        assert_eq!(Some(relayed), Profile::named("validated+names+relay"));
        for name in [
            "validated+relay",
            "lean+names",
            "apple+names",
            "lean+relay+relay",
            "validated+names+writeback",
            "lean+",
            "+relay",
            "lean+other",
        ] {
            assert_eq!(Profile::named(name), None, "{name}");
        }
        let writeback = Profile::named("lean+writeback").expect("profile");
        assert!(writeback.writeback_cache);
        for other in [
            Profile::apple(),
            Profile::lean(),
            Profile::notified(),
            Profile::validated(),
            Profile::validated_names(),
        ] {
            assert!(!other.relay_names);
            if other != Profile::validated_names() {
                assert_eq!(other.attr_timeout, other.dir_attr_timeout);
            }
        }
        // Unchanged defaults of the other profiles.
        let lean = Profile::lean();
        assert_eq!(lean.entry_timeout, Duration::from_secs(1));
        assert_eq!(lean.attr_timeout, Duration::from_secs(1));
        assert_eq!(lean.negative_timeout, Some(Duration::from_secs(1)));
    }
}
