//! The guest side of the control protocol, as `hafen-init` (PID 1) runs it on every vsock
//! connection: the frame decoder on the host's byte stream, Protobuf decoding of `HostMessage`,
//! and `control::handle` with its pure parts: port mappings (validation, conflicts, nftables
//! rendering and the netlink batch), share validation and shutdown plans. Root file system
//! operations check the request and build a plan without mounting or changing anything.
//!
//! Input: the byte stream the host sends (frames of a 4-byte big-endian length + Protobuf).

#![no_main]

use std::time::Duration;

use std::net::Ipv4Addr;

use hafen_fuzz::guest::{NoMounter, RenderingFirewall, RenderingNet};
use hafen_guest_api::v1::{
    DataDiskState, DataDiskStatus, GuestMessage, GuestProcess, HostMessage, ListProcessesResponse,
    Request, Response, RootfsFile, ServiceState, ServiceStatus, guest_message, host_message,
    request,
};
use hafen_guest_api::{FrameDecoder, encode_frame};
use hafen_init::bridge::Networking;
use hafen_init::control::{self, GuestInfo};
use hafen_init::network::Lease;
use hafen_init::ports::PortForwarding;
use hafen_init::shares::Shares;
use hafen_init::workdir;
use libfuzzer_sys::fuzz_target;

fn info() -> GuestInfo {
    GuestInfo {
        kernel_release: "6.12.0-hafen".to_owned(),
        uptime: Duration::from_secs(42),
        containerd: ServiceStatus {
            state: ServiceState::Running.into(),
            ..ServiceStatus::default()
        },
        data_disk: DataDiskStatus {
            state: DataDiskState::Mounted.into(),
            device: "/dev/vdb".to_owned(),
            size_bytes: 64 << 30,
            used_bytes: 1 << 30,
            available_bytes: 60 << 30,
            error: String::new(),
            discard: true,
        },
        // VZ's NAT, as its DHCP server leases it.
        uplink: Some(Lease {
            address: Ipv4Addr::new(192, 168, 64, 2),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(192, 168, 64, 1)),
            dns: vec![Ipv4Addr::new(192, 168, 64, 1)],
            server: Ipv4Addr::new(192, 168, 64, 1),
            timing: None,
        }),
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
    let mut net = Networking::new(RenderingNet::default());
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
            // PID 1 dispatches MakeWorkdir before the generic handler. Exercise the same
            // validation and response path with a stand-in for the writable mount.
            if let Some(host_message::Message::Request(Request {
                id,
                kind: Some(request::Kind::MakeWorkdir(request)),
            })) = &message.message
            {
                let kind = control::make_workdir_kind(request, |_| Ok(workdir::Outcome::Created));
                let reply = GuestMessage {
                    message: Some(guest_message::Message::Response(Response {
                        id: *id,
                        kind: Some(kind),
                    })),
                };
                encode_frame(&reply).expect("a working directory reply fits in a frame");
                continue;
            }
            // PID 1 answers ListProcesses itself, too; a stand-in for `/proc` reports every PID
            // with the longest command line it may have.
            if let Some(host_message::Message::Request(Request {
                id,
                kind: Some(request::Kind::ListProcesses(request)),
            })) = &message.message
            {
                let kind = control::list_processes_kind(request, |pids| ListProcessesResponse {
                    processes: pids
                        .iter()
                        .map(|&pid| GuestProcess {
                            pid,
                            args: vec![
                                "\u{fffd}".to_owned();
                                hafen_guest_api::MAX_PROCESS_ARGS_LEN / 2
                            ],
                            ..GuestProcess::default()
                        })
                        .collect(),
                    ..ListProcessesResponse::default()
                });
                let reply = GuestMessage {
                    message: Some(guest_message::Message::Response(Response {
                        id: *id,
                        kind: Some(kind),
                    })),
                };
                encode_frame(&reply).expect("a process list fits in a frame");
                continue;
            }
            // PID 1 answers ReadStats before the generic handler, too; the reader stands in
            // for `/proc`.
            if let Some(host_message::Message::Request(Request {
                id,
                kind: Some(request::Kind::ReadStats(request)),
            })) = &message.message
            {
                let kind = control::read_stats_kind(request, |path| {
                    Ok((path == "/proc/stat")
                        .then(|| "cpu  1 2 3 4 5 6 7\ncpu0 1 2 3 4 5 6 7\n".to_owned()))
                });
                let reply = GuestMessage {
                    message: Some(guest_message::Message::Response(Response {
                        id: *id,
                        kind: Some(kind),
                    })),
                };
                encode_frame(&reply).expect("a stats reply fits in a frame");
                continue;
            }
            // `NotifyFileChanges` touches paths in mounted shares (a real `chmod`); with no
            // share mounted it only validates them, which is the part to fuzz.
            let handled = if is_notify(&message) {
                control::handle(
                    message,
                    info,
                    &mut ports,
                    &mut Shares::new(NoMounter),
                    &mut net,
                    |_| unreachable!("not a ReadRootfsFiles request"),
                    |_| unreachable!("not a CopyUp request"),
                )
            } else {
                control::handle(
                    message,
                    info,
                    &mut ports,
                    &mut shares,
                    &mut net,
                    |plan| {
                        Ok(plan
                            .paths
                            .iter()
                            .map(|_| RootfsFile {
                                found: false,
                                content: Vec::new(),
                            })
                            .collect())
                    },
                    // A checked copy-up plan copies nothing: the target is not empty.
                    |_| Ok(false),
                )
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
