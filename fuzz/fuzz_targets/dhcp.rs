//! DHCP answers as `hafen-init`'s uplink receives them on `eth0` (VZ's NAT DHCP server, or
//! anything else on the segment): BOOTP header and option parsing, the lease an ACK grants, its
//! renewal timing and the resolver configuration written from it.
//!
//! Input: one UDP payload from port 67.

#![no_main]

use std::net::Ipv4Addr;

use hafen_init::dhcp::{self, MessageType};
use hafen_init::network::{Lease, Timing, resolv_conf};
use libfuzzer_sys::fuzz_target;

const SERVER: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);

fuzz_target!(|packet: &[u8]| {
    // The client only accepts answers to its own transaction and hardware address; take them
    // from the packet so the fuzzer reaches the options.
    let xid = packet
        .get(4..8)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_be_bytes);
    let mac: [u8; 6] = packet
        .get(28..34)
        .and_then(|b| b.try_into().ok())
        .unwrap_or_default();
    let Some(reply) = dhcp::parse(packet, xid, mac) else {
        return;
    };
    if let Some(timing) = Timing::new(reply.lease_time, reply.renewal_time, reply.rebinding_time) {
        assert!(timing.renew <= timing.rebind && timing.rebind <= timing.expiry);
        assert!(
            !timing.renew.is_zero(),
            "a zero T1 would make the client spin"
        );
    }
    if reply.kind == MessageType::Offer {
        let _ = dhcp::request(xid, mac, reply.address, reply.server.unwrap_or(SERVER));
    }
    let Ok(lease) = Lease::from_ack(&reply, SERVER) else {
        return;
    };
    assert!(lease.prefix_len() <= 32);
    let _ = lease.same_address(&lease) && lease.same_network(&lease);
    let (address, router, dns) = lease.describe();
    let _ = format!("{address} {router} {dns}");
    let _ = dhcp::renew(xid, mac, lease.address);
    let conf = resolv_conf("eth0", &lease.dns);
    assert!(
        conf.lines()
            .filter(|line| line.starts_with("nameserver"))
            .count()
            <= 3
    );
});
