//! The host side of the control protocol, as `hafend` runs it against the guest: the `Hello`
//! handshake and every typed call, reading whatever a misbehaving or compromised guest sends
//! (frame decoding, Protobuf decoding of `GuestMessage`, response matching by id, the checks
//! of each response kind). A crash here would take down the daemon.
//!
//! Input: the byte stream the guest sends, which then ends.

#![no_main]

use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use hafen_guest_api::client::ControlClient;
use hafen_guest_api::v1::{
    IpFamily, PortMapping, PortMappingKey, PortProtocol, RootfsMount, Sandbox, Share,
    ShutdownAction,
};
use libfuzzer_sys::fuzz_target;

fn mapping() -> PortMapping {
    PortMapping {
        protocol: PortProtocol::Tcp.into(),
        published_port: 8080,
        target_address: "10.88.0.2".to_owned(),
        target_port: 80,
        owner: "c1".to_owned(),
    }
}

fuzz_target!(|data: &[u8]| {
    let (client_end, mut guest_end) = UnixStream::pair().expect("a socket pair");
    let guest_input = data.to_vec();
    // The fake guest: sends the input, then only reads (so the client's writes never block).
    let guest = thread::spawn(move || {
        let _ = guest_end.write_all(&guest_input);
        let _ = guest_end.shutdown(Shutdown::Write);
        let mut sink = [0; 4096];
        while matches!(guest_end.read(&mut sink), Ok(n) if n > 0) {}
    });

    if let Ok(mut client) = ControlClient::handshake(client_end, Duration::from_secs(5)) {
        let _ = client.hello();
        let _ = client.ping();
        let _ = client.get_info();
        let _ = client.list_port_mappings();
        let _ = client.add_port_mappings(vec![mapping()]);
        let _ = client.read_rootfs_files(
            vec![RootfsMount {
                r#type: "overlay".to_owned(),
                source: "overlay".to_owned(),
                options: vec!["lowerdir=/a:/b".to_owned()],
            }],
            vec!["/etc/passwd".to_owned(), "/etc/group".to_owned()],
        );
        let _ = client.mount_shares(vec![Share {
            tag: "users".to_owned(),
            mount_point: "/Users".to_owned(),
            ..Share::default()
        }]);
        let _ = client.notify_file_changes(vec!["/Users/me/app/index.js".to_owned()]);
        let _ = client.remove_port_mappings(
            vec![PortMappingKey {
                protocol: PortProtocol::Tcp.into(),
                family: IpFamily::Ipv4.into(),
                published_port: 8080,
            }],
            String::new(),
        );
        // Keep the response IDs in seeds/guest_client/session in this order.
        let mounts = vec![RootfsMount {
            r#type: "bind".to_owned(),
            source: "/snapshots/1/fs".to_owned(),
            options: vec!["rw".to_owned()],
        }];
        let _ = client.copy_up(
            mounts.clone(),
            "/app".to_owned(),
            "/snapshots/2/fs".to_owned(),
        );
        let _ = client.make_workdir(mounts, "/new/subfolder".to_owned());
        let _ = client.configure_networks(Vec::new());
        let id = "a".repeat(64);
        let _ = client.configure_sandbox(Sandbox {
            id: id.clone(),
            host_network: true,
            ..Sandbox::default()
        });
        let _ = client.remove_sandbox(id);
        let _ = client.shutdown(ShutdownAction::PowerOff, Duration::ZERO);
    }
    guest.join().expect("the fake guest does not panic");
});
