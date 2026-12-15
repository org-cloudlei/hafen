//! The route helper's XPC interface: three requests, one reply shape.
//!
//! A message is a flat XPC dictionary of string and `uint64` fields, so neither side parses
//! anything nested. Lists are comma-separated prefixes. The interface is deliberately tiny:
//!
//! | `op` | Fields | Effect |
//! |---|---|---|
//! | `status` | – | nothing; replies with the caller's routes |
//! | `sync` | `gateway`, `destinations` | makes the caller's routes exactly `destinations` through `gateway` |
//! | `clear` | – | removes the caller's routes |
//!
//! Routes belong to the XPC connection that created them: when it closes (the client exits or
//! crashes), the helper removes them. A client can never see or change another client's routes.

use std::net::Ipv4Addr;

use crate::prefix::Ipv4Prefix;

/// The launchd Mach service name of the helper (provisional until the app's bundle identifier is
/// fixed together with Developer ID signing, #33).
pub const SERVICE_NAME: &str = "dev.hafen.helper";

/// Version of this protocol; a peer with another version is refused.
pub const VERSION: u64 = 1;

/// Longest string field accepted.
pub const MAX_FIELD: usize = 4096;

/// A field value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    U64(u64),
}

/// A request to the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Status,
    Sync {
        gateway: Ipv4Addr,
        destinations: Vec<Ipv4Prefix>,
    },
    Clear,
}

/// The state of the caller's routes after a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    /// The gateway of the routes, if there are any.
    pub gateway: Option<Ipv4Addr>,
    /// Routes in place.
    pub active: Vec<Ipv4Prefix>,
    /// Requested destinations that were refused, and why.
    pub rejected: Vec<(Ipv4Prefix, String)>,
}

/// A malformed message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version {0} (expected {VERSION})")]
    Version(u64),
    #[error("missing or mistyped field `{0}`")]
    Field(&'static str),
    #[error("field `{0}` is too long")]
    TooLong(&'static str),
    #[error("unknown operation `{0}`")]
    Op(String),
    #[error("field `{0}`: {1}")]
    Invalid(&'static str, String),
}

type Fields = Vec<(&'static str, Value)>;

fn string<'a>(
    get: &impl Fn(&str) -> Option<Value>,
    key: &'static str,
    buffer: &'a mut String,
) -> Result<&'a str, ProtocolError> {
    match get(key) {
        Some(Value::Str(value)) if value.len() > MAX_FIELD => Err(ProtocolError::TooLong(key)),
        Some(Value::Str(value)) => {
            *buffer = value;
            Ok(buffer)
        }
        _ => Err(ProtocolError::Field(key)),
    }
}

fn check_version(get: &impl Fn(&str) -> Option<Value>) -> Result<(), ProtocolError> {
    match get("version") {
        Some(Value::U64(VERSION)) => Ok(()),
        Some(Value::U64(other)) => Err(ProtocolError::Version(other)),
        _ => Err(ProtocolError::Field("version")),
    }
}

fn prefixes(text: &str, key: &'static str) -> Result<Vec<Ipv4Prefix>, ProtocolError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<&str> = text.split(',').collect();
    if items.len() > crate::policy::MAX_ROUTES {
        return Err(ProtocolError::Invalid(key, "too many prefixes".to_owned()));
    }
    items
        .into_iter()
        .map(|item| {
            item.parse().map_err(|error: crate::prefix::PrefixError| {
                ProtocolError::Invalid(key, error.to_string())
            })
        })
        .collect()
}

fn join(prefixes: &[Ipv4Prefix]) -> String {
    prefixes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

impl Request {
    /// The message fields.
    #[must_use]
    pub fn encode(&self) -> Fields {
        let mut fields = vec![("version", Value::U64(VERSION))];
        match self {
            Self::Status => fields.push(("op", Value::Str("status".to_owned()))),
            Self::Clear => fields.push(("op", Value::Str("clear".to_owned()))),
            Self::Sync {
                gateway,
                destinations,
            } => {
                fields.push(("op", Value::Str("sync".to_owned())));
                fields.push(("gateway", Value::Str(gateway.to_string())));
                fields.push(("destinations", Value::Str(join(destinations))));
            }
        }
        fields
    }

    /// Reads a request from message fields (`get` looks one up).
    ///
    /// # Errors
    ///
    /// If a field is missing, mistyped, too long or malformed, or the version differs.
    pub fn decode(get: impl Fn(&str) -> Option<Value>) -> Result<Self, ProtocolError> {
        check_version(&get)?;
        let mut buffer = String::new();
        let op = string(&get, "op", &mut buffer)?.to_owned();
        match op.as_str() {
            "status" => Ok(Self::Status),
            "clear" => Ok(Self::Clear),
            "sync" => {
                let gateway = string(&get, "gateway", &mut buffer)?
                    .parse()
                    .map_err(|_| ProtocolError::Invalid("gateway", "not an IPv4 address".into()))?;
                let destinations =
                    prefixes(string(&get, "destinations", &mut buffer)?, "destinations")?;
                Ok(Self::Sync {
                    gateway,
                    destinations,
                })
            }
            _ => Err(ProtocolError::Op(op.chars().take(32).collect())),
        }
    }
}

/// Encodes the helper's answer: a [`Reply`] or an error message.
#[must_use]
pub fn encode_reply(reply: &Result<Reply, String>) -> Fields {
    let mut fields = vec![("version", Value::U64(VERSION))];
    match reply {
        Err(error) => {
            let mut error = error.clone();
            error.truncate(MAX_FIELD);
            fields.push(("error", Value::Str(error)));
        }
        Ok(reply) => {
            if let Some(gateway) = reply.gateway {
                fields.push(("gateway", Value::Str(gateway.to_string())));
            }
            fields.push(("active", Value::Str(join(&reply.active))));
            let mut rejected = reply
                .rejected
                .iter()
                .map(|(d, why)| format!("{d}={}", why.replace(['\n', '='], " ")))
                .collect::<Vec<_>>()
                .join("\n");
            rejected.truncate(MAX_FIELD);
            fields.push(("rejected", Value::Str(rejected)));
        }
    }
    fields
}

/// Reads the helper's answer: `Err` carries the helper's error message.
///
/// # Errors
///
/// [`ProtocolError`] if the reply itself is malformed.
pub fn decode_reply(
    get: impl Fn(&str) -> Option<Value>,
) -> Result<Result<Reply, String>, ProtocolError> {
    check_version(&get)?;
    let mut buffer = String::new();
    if let Ok(error) = string(&get, "error", &mut buffer) {
        return Ok(Err(error.to_owned()));
    }
    let gateway = match get("gateway") {
        None => None,
        Some(Value::Str(text)) => Some(
            text.parse()
                .map_err(|_| ProtocolError::Invalid("gateway", "not an IPv4 address".into()))?,
        ),
        Some(Value::U64(_)) => return Err(ProtocolError::Field("gateway")),
    };
    let active = prefixes(string(&get, "active", &mut buffer)?, "active")?;
    let mut rejected = Vec::new();
    for line in string(&get, "rejected", &mut buffer)?.lines() {
        let (destination, why) = line
            .split_once('=')
            .ok_or_else(|| ProtocolError::Invalid("rejected", "missing `=`".to_owned()))?;
        let destination = destination
            .parse()
            .map_err(|error: crate::prefix::PrefixError| {
                ProtocolError::Invalid("rejected", error.to_string())
            })?;
        rejected.push((destination, why.to_owned()));
    }
    Ok(Ok(Reply {
        gateway,
        active,
        rejected,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup(fields: Fields) -> impl Fn(&str) -> Option<Value> {
        let map: HashMap<&'static str, Value> = fields.into_iter().collect();
        move |key| map.get(key).cloned()
    }

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    #[test]
    fn requests_round_trip() {
        for request in [
            Request::Status,
            Request::Clear,
            Request::Sync {
                gateway: Ipv4Addr::new(192, 168, 64, 5),
                destinations: vec![p("172.17.0.0/16"), p("172.18.0.0/16")],
            },
            Request::Sync {
                gateway: Ipv4Addr::new(192, 168, 64, 5),
                destinations: Vec::new(),
            },
        ] {
            assert_eq!(Request::decode(lookup(request.encode())), Ok(request));
        }
    }

    #[test]
    fn replies_round_trip() {
        for reply in [
            Ok(Reply::default()),
            Ok(Reply {
                gateway: Some(Ipv4Addr::new(192, 168, 64, 5)),
                active: vec![p("172.17.0.0/16")],
                rejected: vec![(p("10.0.0.0/8"), "overlaps the route 10.20.0.0/16".into())],
            }),
            Err("not root".to_owned()),
        ] {
            assert_eq!(decode_reply(lookup(encode_reply(&reply))), Ok(reply));
        }
    }

    #[test]
    fn refuses_malformed_requests() {
        let sync = |gateway: &str, destinations: &str| {
            vec![
                ("version", Value::U64(VERSION)),
                ("op", Value::Str("sync".into())),
                ("gateway", Value::Str(gateway.into())),
                ("destinations", Value::Str(destinations.into())),
            ]
        };
        assert_eq!(
            Request::decode(lookup(vec![("op", Value::Str("status".into()))])),
            Err(ProtocolError::Field("version"))
        );
        assert_eq!(
            Request::decode(lookup(vec![
                ("version", Value::U64(2)),
                ("op", Value::Str("status".into()))
            ])),
            Err(ProtocolError::Version(2))
        );
        assert_eq!(
            Request::decode(lookup(vec![
                ("version", Value::U64(VERSION)),
                ("op", Value::U64(1))
            ])),
            Err(ProtocolError::Field("op"))
        );
        assert!(matches!(
            Request::decode(lookup(vec![
                ("version", Value::U64(VERSION)),
                ("op", Value::Str("exec".into()))
            ])),
            Err(ProtocolError::Op(_))
        ));
        for (gateway, destinations) in [
            ("192.168.64.5", "172.17.0.0/16,"),
            ("192.168.64.5", "172.17.0.1/16"),
            ("192.168.64.5", "172.17.0.0/16;rm"),
            ("192.168.64.5/24", "172.17.0.0/16"),
            ("::1", "172.17.0.0/16"),
        ] {
            assert!(
                Request::decode(lookup(sync(gateway, destinations))).is_err(),
                "{gateway} {destinations}"
            );
        }
        let long = "172.17.0.0/16,".repeat(400);
        assert_eq!(
            Request::decode(lookup(sync("192.168.64.5", &long))),
            Err(ProtocolError::TooLong("destinations"))
        );
        let many = vec!["10.0.0.0/24"; crate::policy::MAX_ROUTES + 1].join(",");
        assert!(Request::decode(lookup(sync("192.168.64.5", &many))).is_err());
    }
}
