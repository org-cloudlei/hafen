//! The FUSE wire format of the experimental own file server (`hafen-fuse`, RFC 0001): the
//! host parses every request the guest kernel sends (`abi::Request::parse`), and the guest's
//! relay splits the host's byte stream by the length fields and recognises barriers
//! (`abi::out_len`, `abi::barrier_id`). Both sides of the vsock connection are untrusted to the
//! other, so none of this may panic, and a name the parser accepts must never escape its
//! directory.
//!
//! Input: a stream of messages, each starting with its 32-bit native-endian length, as they
//! arrive on `/dev/fuse` or the vsock stream.

#![no_main]

use std::os::unix::ffi::OsStrExt as _;

use hafen_fuse::abi::{self, Op, Request};
use libfuzzer_sys::fuzz_target;

fn check_name(name: &std::ffi::OsStr) {
    let name = name.as_bytes();
    assert!(
        !name.is_empty() && name != b"." && name != b"..",
        "accepted {name:?}"
    );
    assert!(
        !name.contains(&b'/') && !name.contains(&0),
        "accepted {name:?}"
    );
}

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    while let Some(len) = abi::in_len(rest) {
        let len = len.clamp(4, rest.len());
        let (message, tail) = rest.split_at(len);
        rest = tail;
        let _ = abi::barrier_id(message);
        let Ok(request) = Request::parse(message) else {
            continue;
        };
        assert_eq!(request.header.len as usize, message.len());
        match request.op {
            Op::Lookup { name }
            | Op::Symlink { name, .. }
            | Op::Mknod { name, .. }
            | Op::Mkdir { name, .. }
            | Op::Unlink { name }
            | Op::Rmdir { name }
            | Op::Link { name, .. }
            | Op::Create { name, .. } => check_name(name),
            Op::Rename { old, new, .. } => {
                check_name(old);
                check_name(new);
            }
            Op::Write { data, .. } => assert!(data.len() < message.len()),
            Op::BatchForget { items } => assert!(items.len() * 16 < message.len()),
            _ => {}
        }
    }
});
