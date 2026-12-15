//! The guest side of the control protocol, as `hafen-init` (PID 1) runs it on every vsock
//! connection: the frame decoder on the host's byte stream, Protobuf decoding of `HostMessage`,
//! and `control::handle` with its pure parts: port mappings (validation, conflicts, nftables
//! rendering and the netlink batch), share validation, `ReadRootfsFiles` planning and shutdown
//! plans. A crash here would take down PID 1 and with it the VM.
//!
//! Input: the byte stream the host sends (frames of a 4-byte big-endian length + Protobuf).

#![no_main]

use std::time::Duration;

use hafen_fuzz::guest::{NoMounter, RenderingFirewall};
use hafen_guest_api::v1::{
    HostMessage, RootfsFile, ServiceState, ServiceStatus, host_message, request,
};
use hafen_guest_api::{FrameDecoder, encode_frame};
use hafen_init::control::{self, GuestInfo};
use hafen_init::ports::PortForwarding;
use hafen_init::shares::Shares;
use libfuzzer_sys::fuzz_target;

fn info() -> GuestInfo {
    GuestInfo {
        kernel_release: "6.12.0-hafen".to_owned(),
        uptime: Duration::from_secs(42),
        containerd: ServiceStatus {
            state: ServiceState::Running.into(),
            ..ServiceStatus::default()
        },
    }
}

fn is_notify(message: &HostMessage) -> bool {
    matches!(
        &message.message,
        Some(host_message::Message::Request(request))
            if matches!(request.kind, Some(request::Kind::NotifyFileChanges(_)))
    )
}

fuzz_target!(|data: &[u8]| {
    let mut ports = PortForwarding::new(RenderingFirewall);
    let mut shares = Shares::new(NoMounter);
    let mut decoder = FrameDecoder::new();
    // As the event loop reads: in pieces of whatever size the socket returns.
    for chunk in data.chunks(97) {
        decoder.push(chunk);
        loop {
            let message = match decoder.next_frame::<HostMessage>() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                // The connection is closed after a framing error.
                Err(_) => return,
            };
            // `NotifyFileChanges` touches paths in mounted shares (a real `chmod`); with no
            // share mounted it only validates them, which is the part to fuzz.
            let handled = if is_notify(&message) {
                control::handle(
                    message,
                    info,
                    &mut ports,
                    &mut Shares::new(NoMounter),
                    |_| unreachable!("not a ReadRootfsFiles request"),
                )
            } else {
                control::handle(message, info, &mut ports, &mut shares, |plan| {
                    Ok(plan
                        .paths
                        .iter()
                        .map(|_| RootfsFile {
                            found: false,
                            content: Vec::new(),
                        })
                        .collect())
                })
            };
            if let Some(handled) = handled {
                encode_frame(&handled.reply).expect("a reply fits in a frame");
                if let Some(plan) = handled.shutdown {
                    let _ = plan.container_grace_period();
                }
            }
        }
    }
});
