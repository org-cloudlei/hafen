//! Control connection over a real socket. Linux only: runs in CI on the ARM Linux runner.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use hafen_guest_api::v1::{
    GuestMessage, HostMessage, PingRequest, Request, guest_message, host_message, request,
};
use hafen_guest_api::{FrameDecoder, MAX_FRAME_LEN, encode_frame};
use hafen_init::control;
use hafen_init::pid1::Connection;

fn pair() -> (Connection, UnixStream) {
    let (guest, host) = UnixStream::pair().expect("socketpair");
    guest.set_nonblocking(true).expect("non-blocking");
    (Connection::new(OwnedFd::from(guest)), host)
}

fn ping(id: u64) -> HostMessage {
    HostMessage {
        message: Some(host_message::Message::Request(Request {
            id,
            kind: Some(request::Kind::Ping(PingRequest {})),
        })),
    }
}

fn read_message(host: &mut UnixStream) -> GuestMessage {
    let mut decoder = FrameDecoder::new();
    let mut buf = [0; 256];
    loop {
        if let Some(message) = decoder.next_frame().expect("valid frame") {
            return message;
        }
        let n = host.read(&mut buf).expect("read");
        assert_ne!(n, 0, "guest closed the connection");
        decoder.push(&buf[..n]);
    }
}

#[test]
fn sends_hello_and_receives_requests() {
    let (mut guest, mut host) = pair();
    guest.send(&control::hello()).expect("send hello");
    assert!(matches!(
        read_message(&mut host).message,
        Some(guest_message::Message::Hello(_))
    ));

    let mut stream = encode_frame(&ping(1)).expect("encode");
    stream.extend(encode_frame(&ping(2)).expect("encode"));
    host.write_all(&stream).expect("write");
    let received = guest.receive().expect("receive");
    assert_eq!(received.messages, vec![ping(1), ping(2)]);
    assert!(!received.closed);
}

#[test]
fn receive_without_data_does_not_block() {
    let (mut guest, _host) = pair();
    let received = guest.receive().expect("receive");
    assert_eq!(received.messages, []);
    assert!(!received.closed);
}

#[test]
fn partial_frame_is_kept_until_complete() {
    let (mut guest, mut host) = pair();
    let frame = encode_frame(&ping(7)).expect("encode");
    let (first, rest) = frame.split_at(3);
    host.write_all(first).expect("write");
    assert_eq!(guest.receive().expect("receive").messages, []);
    host.write_all(rest).expect("write");
    assert_eq!(guest.receive().expect("receive").messages, vec![ping(7)]);
}

#[test]
fn reports_closed_connection() {
    let (mut guest, mut host) = pair();
    host.write_all(&encode_frame(&ping(3)).expect("encode"))
        .expect("write");
    drop(host);
    let received = guest.receive().expect("receive");
    assert_eq!(received.messages, vec![ping(3)]);
    assert!(received.closed);
}

#[test]
fn oversized_frame_is_invalid_data() {
    let (mut guest, mut host) = pair();
    let len = u32::try_from(MAX_FRAME_LEN + 1).expect("fits");
    host.write_all(&len.to_be_bytes()).expect("write");
    let error = guest.receive().expect_err("must reject");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}
