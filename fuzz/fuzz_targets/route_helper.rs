//! The privileged route helper's untrusted inputs (`hafen-net`): the request fields an XPC
//! client sends (`Request::decode`), the reply fields the client reads back (`decode_reply`),
//! and the kernel's `NET_RT_DUMP` table (`rtmsg::parse_dump`), followed by the policy
//! (`check_gateway`, `plan`) on what was parsed.
//!
//! Input: `op \0 gateway \0 destinations \0 routing table dump`. The same text fields are
//! decoded once as a request and once as a reply (`gateway`, `active`, `rejected`).

#![no_main]

use std::collections::BTreeSet;

use hafen_fuzz::split;
use hafen_net::policy::{self, HostNetwork, Interface, Owned};
use hafen_net::protocol::{self, Request, Value};
use hafen_net::rtmsg;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let parts = split(data, b"\0", 4);
    let text = |i: usize| String::from_utf8_lossy(parts.get(i).copied().unwrap_or_default());
    let (op, gateway, destinations) = (text(0), text(1), text(2));

    let request = Request::decode(|key| match key {
        "version" => Some(Value::U64(protocol::VERSION)),
        "op" => Some(Value::Str(op.to_string())),
        "gateway" => Some(Value::Str(gateway.to_string())),
        "destinations" => Some(Value::Str(destinations.to_string())),
        _ => None,
    });
    if let Ok(request) = &request {
        // What a client encodes decodes to the same request.
        let fields = request.encode();
        let again = Request::decode(|key| {
            fields
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
        });
        assert_eq!(again.as_ref(), Ok(request));
    }
    let _ = protocol::decode_reply(|key| match key {
        "version" => Some(Value::U64(protocol::VERSION)),
        "gateway" => Some(Value::Str(gateway.to_string())),
        "active" => Some(Value::Str(op.to_string())),
        "rejected" => Some(Value::Str(destinations.to_string())),
        _ => None,
    });

    let dump = parts.get(3).copied().unwrap_or_default();
    let Ok(routes) = rtmsg::parse_dump(dump) else {
        return;
    };
    let host = HostNetwork {
        interfaces: vec![Interface {
            name: "bridge100".into(),
            address: std::net::Ipv4Addr::new(192, 168, 64, 1),
            prefix: 24,
        }],
        routes: routes
            .into_iter()
            .map(|r| r.into_route(Some("bridge100".into())))
            .collect(),
    };
    let _ = policy::stale(&host);
    if let Ok(Request::Sync {
        gateway,
        destinations,
    }) = request
        && policy::check_gateway(&host, gateway).is_ok()
    {
        let plan = policy::plan(
            &host,
            &Owned::default(),
            &BTreeSet::new(),
            gateway,
            &destinations,
        );
        assert!(plan.add.len() <= policy::MAX_ROUTES);
        for destination in &plan.add {
            assert!(destination.is_private());
            assert!(
                host.interfaces
                    .iter()
                    .all(|i| !i.network().overlaps(*destination))
            );
        }
    }
});
