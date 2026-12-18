//! The guest half of the transport: copies FUSE messages between `/dev/fuse` and a byte stream
//! to the host (vsock in `hafen-init`).
//!
//! Three threads, each blocking in a `read` or `write` (no polling, no CPU while idle):
//!
//! - **requests**: `/dev/fuse` → stream, one whole request per `read`;
//! - **replies**: stream → `/dev/fuse`, one whole reply per `write`;
//! - **notifications**: stream messages with `unique == 0` (cache invalidations) go to their
//!   own thread. The kernel may block a notification until a pending request in the same
//!   directory is answered; written by the replies thread, that reply could never arrive.
//!   After the notifications before a barrier ([`crate::abi::HAFEN_BARRIER`]) are written, this
//!   thread confirms the barrier to the host.
//!
//! When the host closes the stream, the relay closes its descriptors of `/dev/fuse`; the last
//! close aborts the FUSE connection, so processes in the guest get `ENOTCONN` instead of hanging.
//! When the file system is unmounted, reading `/dev/fuse` ends and the relay shuts the stream
//! down.

use std::fs::File;
use std::io::{self, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;

use std::sync::{Arc, Mutex, PoisonError};

use crate::abi::{barrier_ack, barrier_id};
use crate::session::{MessageFd, Sink as _, Source as _, StreamSource};

/// Stack of a relay thread: buffers are on the heap.
const STACK_SIZE: usize = 128 * 1024;

/// Relays between `dev` (`/dev/fuse` of one mount) and `stream` to the host until either side
/// ends. Blocks; returns when all three threads are done. (A vsock socket is wrapped as a
/// [`UnixStream`]: only `read`, `write` and `shutdown` are used.)
///
/// # Errors
///
/// The stream cannot be cloned or a thread could not be started.
pub fn relay(dev: File, stream: UnixStream) -> io::Result<()> {
    let from_host = stream.try_clone()?;
    // Requests and barrier acknowledgements share the way to the host, one message at a time.
    let to_host = Arc::new(Mutex::new(stream));
    let ack_to_host = Arc::clone(&to_host);
    let send = |to_host: &Mutex<UnixStream>, message: &[u8]| {
        let mut stream = to_host.lock().unwrap_or_else(PoisonError::into_inner);
        stream.write_all(message).and_then(|()| stream.flush())
    };
    let mut requests = MessageFd::new(dev);
    let replies = requests.sink();
    let notifications = requests.sink();
    let (notify_tx, notify_rx) = mpsc::channel::<Vec<u8>>();

    let notifier = thread::Builder::new()
        .name("fuse-notify".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            for message in notify_rx {
                if let Some(id) = barrier_id(&message) {
                    // Everything before it is written to the kernel: confirm.
                    if let Err(error) = send(&ack_to_host, &barrier_ack(id)) {
                        tracing::debug!(%error, "cannot confirm a barrier");
                    }
                    continue;
                }
                if let Err(error) = notifications.send(&message) {
                    tracing::debug!(%error, "cannot deliver a FUSE notification");
                }
            }
        })?;
    let from_host = thread::Builder::new()
        .name("fuse-replies".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let mut source = StreamSource::replies(from_host);
            let mut buf = Vec::new();
            loop {
                match source.next(&mut buf) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(%error, "FUSE stream from the host failed");
                        break;
                    }
                }
                // unique is at bytes 8..16 of the reply header.
                let unique = buf
                    .get(8..16)
                    .map_or(1, |b| u64::from_ne_bytes(b.try_into().unwrap_or([0xff; 8])));
                if unique == 0 {
                    if notify_tx.send(std::mem::take(&mut buf)).is_err() {
                        break;
                    }
                } else if let Err(error) = replies.send(&buf) {
                    tracing::debug!(%error, "cannot deliver a FUSE reply");
                    break;
                }
            }
            // Dropping `replies` and `notify_tx` releases this thread's descriptors.
        })?;

    let mut buf = Vec::new();
    loop {
        match requests.next(&mut buf) {
            Ok(true) => {
                if let Err(error) = send(&to_host, &buf) {
                    tracing::warn!(%error, "FUSE stream to the host failed");
                    break;
                }
            }
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(%error, "cannot read /dev/fuse");
                break;
            }
        }
    }
    // Unmounted or the host is gone: end the stream in both directions (the host may keep its
    // end open for notifications; the replies thread must not wait for it), and close our
    // descriptor of /dev/fuse.
    let _ = to_host
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .shutdown(Shutdown::Both);
    drop(requests);
    let _ = from_host.join();
    let _ = notifier.join();
    Ok(())
}
