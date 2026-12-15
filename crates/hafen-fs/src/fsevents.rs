//! A minimal `FSEvents` stream (macOS): file-level events for a set of directories, delivered on
//! a dispatch queue and handed to a channel.
//!
//! `FSEvents` is the system's own change journal: the kernel and `fseventsd` collect the
//! events, the stream wakes this process only when something changed and coalesces bursts for
//! `latency`. An idle stream costs no CPU and no timers.
//!
//! Plain C API (`CoreServices`), declared here instead of pulling in a bindings crate.

use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc::Sender;
use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};

type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type CFIndex = isize;
type FSEventStreamRef = *mut c_void;
type ConstFSEventStreamRef = *const c_void;

#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
}

type FSEventStreamCallback = extern "C" fn(
    stream: ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
);

/// `kCFStringEncodingUTF8`.
const UTF8: u32 = 0x0800_0100;
/// `kFSEventStreamEventIdSinceNow`.
const SINCE_NOW: u64 = u64::MAX;
/// `kFSEventStreamCreateFlagNoDefer`: deliver the first event of a burst at once.
const CREATE_NO_DEFER: u32 = 0x02;
/// `kFSEventStreamCreateFlagWatchRoot`: report when a watched root moves or disappears.
const CREATE_WATCH_ROOT: u32 = 0x04;
/// `kFSEventStreamCreateFlagFileEvents`: one event per file instead of per directory.
const CREATE_FILE_EVENTS: u32 = 0x10;
/// `FSEventStreamSetExclusionPaths` accepts at most this many paths.
pub const MAX_EXCLUSIONS: usize = 8;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: u8,
    ) -> CFStringRef;
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        count: CFIndex,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFRelease(object: *const c_void);
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        alloc: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *const FSEventStreamContext,
        paths: CFArrayRef,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetExclusionPaths(stream: FSEventStreamRef, paths: CFArrayRef) -> u8;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: *const c_void);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
}

/// Bits of an event's flags (`kFSEventStreamEventFlag…`).
pub mod flags {
    /// Events were coalesced or dropped below this directory: rescan it.
    pub const MUST_SCAN_SUB_DIRS: u32 = 0x01;
    /// A watched root changed (moved, deleted).
    pub const ROOT_CHANGED: u32 = 0x20;
    /// The item is a directory.
    pub const ITEM_IS_DIR: u32 = 0x0002_0000;
}

/// One change reported by the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The changed path (canonical, as the kernel sees it).
    pub path: PathBuf,
    /// `kFSEventStreamEventFlag…` bits, see [`flags`].
    pub flags: u32,
}

/// What the callback sends: one batch per callback.
pub type Batch = Vec<Event>;

/// A running `FSEvents` stream. Stops when dropped.
pub struct Stream {
    raw: FSEventStreamRef,
    queue: DispatchRetained<DispatchQueue>,
    /// Owned by the stream's context; freed after the stream is invalidated.
    sender: *mut Sender<Batch>,
}

// SAFETY: the stream is only started and stopped through `&mut self`/drop, and FSEvents' C API
// may be called from any thread. The sender box is only touched by the callback (on `queue`)
// and freed after the stream is invalidated and the queue drained.
unsafe impl Send for Stream {}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream").finish_non_exhaustive()
    }
}

/// A CoreFoundation array of strings, released on drop.
struct CfPaths(CFArrayRef);

impl CfPaths {
    fn new<'a>(paths: impl Iterator<Item = &'a Path>) -> io::Result<Self> {
        let mut strings = Vec::new();
        for path in paths {
            let bytes = path.as_os_str().as_bytes();
            let len = CFIndex::try_from(bytes.len()).map_err(io::Error::other)?;
            // SAFETY: `bytes` is valid for `len` bytes; the string copies them.
            let string =
                unsafe { CFStringCreateWithBytes(ptr::null(), bytes.as_ptr(), len, UTF8, 0) };
            if string.is_null() {
                for s in &strings {
                    // SAFETY: created above, released once.
                    unsafe { CFRelease(*s) };
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not valid UTF-8", path.display()),
                ));
            }
            strings.push(string);
        }
        let count = CFIndex::try_from(strings.len()).map_err(io::Error::other)?;
        // SAFETY: `strings` holds `count` valid CFStrings; the array retains them (type callbacks),
        // so they are released right after.
        let array = unsafe {
            CFArrayCreate(
                ptr::null(),
                strings.as_ptr(),
                count,
                ptr::addr_of!(kCFTypeArrayCallBacks),
            )
        };
        for s in &strings {
            // SAFETY: created above; the array holds its own reference.
            unsafe { CFRelease(*s) };
        }
        if array.is_null() {
            return Err(io::Error::other("CFArrayCreate failed"));
        }
        Ok(Self(array))
    }
}

impl Drop for CfPaths {
    fn drop(&mut self) {
        // SAFETY: created in `new`, released once.
        unsafe { CFRelease(self.0) };
    }
}

extern "C" fn callback(
    _stream: ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    _ids: *const u64,
) {
    // SAFETY: `info` is the `Sender` box of the context, alive until the stream is invalidated;
    // without `kFSEventStreamCreateFlagUseCFTypes`, `paths` is an array of `count` C strings and
    // `flags` an array of `count` flags, valid during the call.
    let (sender, paths, flags) = unsafe {
        (
            &*info.cast::<Sender<Batch>>(),
            std::slice::from_raw_parts(paths.cast::<*const c_char>(), count),
            std::slice::from_raw_parts(flags, count),
        )
    };
    let batch = paths
        .iter()
        .zip(flags)
        .map(|(&path, &flags)| {
            // SAFETY: each entry is a NUL-terminated string (see above).
            let path = unsafe { CStr::from_ptr(path) };
            Event {
                path: PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())),
                flags,
            }
        })
        .collect();
    // The receiver is gone only while the stream stops.
    let _ = sender.send(batch);
}

impl Stream {
    /// Watches `roots` (recursively) except `excluded` (at most [`MAX_EXCLUSIONS`], extra ones
    /// are ignored), coalescing bursts for `latency`, and sends every batch to `sender`.
    ///
    /// # Errors
    ///
    /// If a path is not UTF-8 or the stream cannot be created or started.
    pub fn start<'a>(
        roots: impl Iterator<Item = &'a Path>,
        excluded: &[PathBuf],
        latency: Duration,
        sender: Sender<Batch>,
    ) -> io::Result<Self> {
        let roots = CfPaths::new(roots)?;
        let sender = Box::into_raw(Box::new(sender));
        let context = FSEventStreamContext {
            version: 0,
            info: sender.cast(),
            retain: None,
            release: None,
            copy_description: None,
        };
        // SAFETY: all pointers are valid for the call; the stream copies the context and retains
        // the paths array.
        let stream = unsafe {
            FSEventStreamCreate(
                ptr::null(),
                callback,
                &raw const context,
                roots.0,
                SINCE_NOW,
                latency.as_secs_f64(),
                CREATE_FILE_EVENTS | CREATE_NO_DEFER | CREATE_WATCH_ROOT,
            )
        };
        if stream.is_null() {
            // SAFETY: created above and not shared: the stream does not exist.
            drop(unsafe { Box::from_raw(sender) });
            return Err(io::Error::other("FSEventStreamCreate failed"));
        }
        let queue = DispatchQueue::new("dev.hafen.fs.events", DispatchQueueAttr::SERIAL);
        let mut this = Self {
            raw: stream,
            queue,
            sender,
        };
        if !excluded.is_empty() {
            let excluded =
                CfPaths::new(excluded.iter().take(MAX_EXCLUSIONS).map(PathBuf::as_path))?;
            // SAFETY: valid stream and array; the stream copies the paths. Must be called before
            // the stream starts.
            if unsafe { FSEventStreamSetExclusionPaths(this.raw, excluded.0) } == 0 {
                tracing::warn!("FSEvents did not accept the exclusion paths");
            }
        }
        // SAFETY: valid stream and queue; the stream retains the queue.
        unsafe {
            FSEventStreamSetDispatchQueue(
                this.raw,
                ptr::from_ref::<DispatchQueue>(&this.queue).cast(),
            );
        }
        // SAFETY: valid, scheduled stream.
        if unsafe { FSEventStreamStart(this.raw) } == 0 {
            this.stop();
            return Err(io::Error::other("FSEventStreamStart failed"));
        }
        Ok(this)
    }

    fn stop(&mut self) {
        if self.raw.is_null() {
            return;
        }
        // SAFETY: valid stream; stop and invalidate before the release, as documented.
        unsafe {
            FSEventStreamStop(self.raw);
            FSEventStreamInvalidate(self.raw);
            FSEventStreamRelease(self.raw);
        }
        self.raw = ptr::null_mut();
        // A callback that was already running finishes before this block runs.
        self.queue.exec_sync(|| {});
        // SAFETY: no callback can run any more, so the box has no other user.
        drop(unsafe { Box::from_raw(self.sender) });
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    /// Waits until a batch names `path`; keeps every event seen in `seen`.
    fn wait_for(receiver: &mpsc::Receiver<Batch>, path: &Path, seen: &mut Vec<Event>) -> Event {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let batch = receiver
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no event for {}", path.display()));
            seen.extend(batch);
            if let Some(event) = seen.iter().find(|e| e.path == path) {
                return event.clone();
            }
        }
    }

    #[test]
    fn reports_file_changes_and_skips_excluded_paths() {
        let dir = std::env::temp_dir().join(format!("hafen-fs-events-{}", std::process::id()));
        fs::create_dir_all(dir.join("excluded")).expect("scratch");
        let dir = fs::canonicalize(&dir).expect("canonical");
        let (sender, receiver) = mpsc::channel();
        let stream = Stream::start(
            std::iter::once(dir.as_path()),
            &[dir.join("excluded")],
            Duration::from_millis(10),
            sender,
        )
        .expect("start");

        fs::write(dir.join("excluded/ignored"), b"x").expect("write");
        let file = dir.join("a.js");
        fs::write(&file, b"x").expect("write");
        let mut seen = Vec::new();
        let event = wait_for(&receiver, &file, &mut seen);
        assert_eq!(event.flags & flags::ITEM_IS_DIR, 0);

        let sub = dir.join("sub");
        fs::create_dir(&sub).expect("mkdir");
        let event = wait_for(&receiver, &sub, &mut seen);
        assert_ne!(event.flags & flags::ITEM_IS_DIR, 0);

        drop(stream);
        // Nothing reported the excluded file.
        let excluded = dir.join("excluded/ignored");
        seen.extend(receiver.try_iter().flatten());
        assert!(seen.iter().all(|event| event.path != excluded), "{seen:?}");
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
