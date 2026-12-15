//! Published ports (`docker run -p`/`-P`): parsing `HostConfig.PortBindings` and
//! `Config.ExposedPorts` into what the [`NetworkDriver`](super::NetworkDriver) publishes.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde_json::Value;

/// Transport protocol of a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A container port: `80/tcp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Port {
    pub number: u16,
    pub protocol: Protocol,
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.number, self.protocol)
    }
}

impl FromStr for Port {
    type Err = String;

    /// `80`, `80/tcp` or `53/udp`, as Docker's `nat.NewPort`; `sctp` is not supported.
    fn from_str(text: &str) -> Result<Self, String> {
        let (number, protocol) = text.split_once('/').unwrap_or((text, "tcp"));
        let protocol = match protocol.to_ascii_lowercase().as_str() {
            "" | "tcp" => Protocol::Tcp,
            "udp" => Protocol::Udp,
            "sctp" => return Err(format!("{text}: SCTP ports are not supported by Hafen")),
            _ => return Err(format!("invalid proto: {protocol}")),
        };
        let number = number
            .parse::<u16>()
            .ok()
            .filter(|&n| n != 0)
            .ok_or_else(|| format!("invalid containerPort: {number}"))?;
        Ok(Self { number, protocol })
    }
}

/// One port to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortRequest {
    pub port: Port,
    /// Host address to bind; `None` binds all addresses (`0.0.0.0` and `::`).
    pub host_ip: Option<IpAddr>,
    /// Host ports to try in order (`8080`, `8000-8010`); `None` picks a free ephemeral port.
    pub host_ports: Option<(u16, u16)>,
}

/// A published port as `NetworkSettings.Ports` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PortBinding {
    pub port: Port,
    pub host_ip: IpAddr,
    pub host_port: u16,
}

/// What a container publishes: one request per binding of `PortBindings`, and with
/// `publish_all` (`-P`) one ephemeral binding for every exposed port without one.
pub fn requests(
    bindings: &BTreeMap<String, Value>,
    exposed: &BTreeMap<String, Value>,
    publish_all: bool,
) -> Result<Vec<PortRequest>, String> {
    let mut requests = Vec::new();
    let mut bound = Vec::new();
    for (key, value) in bindings {
        let port: Port = key.parse()?;
        bound.push(port);
        let entries = match value {
            Value::Null => continue,
            Value::Array(entries) => entries,
            _ => return Err(format!("invalid port binding for {key}: expected a list")),
        };
        for entry in entries {
            let field = |name: &str| entry.get(name).and_then(Value::as_str).unwrap_or_default();
            requests.push(PortRequest {
                port,
                host_ip: parse_host_ip(field("HostIp"))?,
                host_ports: parse_host_ports(field("HostPort"))?,
            });
        }
    }
    if publish_all {
        for key in exposed.keys() {
            let port: Port = key.parse()?;
            if !bound.contains(&port) {
                requests.push(PortRequest {
                    port,
                    host_ip: None,
                    host_ports: None,
                });
            }
        }
    }
    Ok(requests)
}

/// `""` binds all addresses of both families; brackets around IPv6 addresses are allowed.
fn parse_host_ip(text: &str) -> Result<Option<IpAddr>, String> {
    let text = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(text);
    if text.is_empty() {
        return Ok(None);
    }
    let address: IpAddr = text
        .parse()
        .map_err(|_| format!("invalid host IP address: {text}"))?;
    Ok(Some(address))
}

/// `""` (any), `8080` or `8000-8010`.
fn parse_host_ports(text: &str) -> Result<Option<(u16, u16)>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    let invalid = || format!("invalid hostPort: {text}");
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let first: u16 = first.parse().map_err(|_| invalid())?;
    let last: u16 = last.parse().map_err(|_| invalid())?;
    if first > last {
        return Err(invalid());
    }
    if first == 0 && last == 0 {
        return Ok(None);
    }
    if first == 0 {
        return Err(invalid());
    }
    Ok(Some((first, last)))
}

/// The addresses a request binds on the host: the given one, or IPv4 and IPv6 "any".
#[must_use]
pub fn host_addresses(request: &PortRequest) -> Vec<IpAddr> {
    match request.host_ip {
        Some(address) => vec![address],
        None => vec![
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        ],
    }
}

/// `NetworkSettings.Ports`: every exposed port, with its bindings or `null`.
#[must_use]
pub fn settings(exposed: &BTreeMap<String, Value>, bindings: &[PortBinding]) -> Value {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for key in exposed.keys() {
        if let Ok(port) = key.parse::<Port>() {
            out.insert(port.to_string(), Value::Null);
        }
    }
    for binding in bindings {
        let entry = out
            .entry(binding.port.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !entry.is_array() {
            *entry = Value::Array(Vec::new());
        }
        if let Value::Array(list) = entry {
            list.push(serde_json::json!({
                "HostIp": binding.host_ip.to_string(),
                "HostPort": binding.host_port.to_string(),
            }));
        }
    }
    serde_json::to_value(out).unwrap_or(Value::Null)
}

/// `Ports` of `GET /containers/json`: one entry per binding, plus exposed ports without one.
#[must_use]
pub fn summary(exposed: &BTreeMap<String, Value>, bindings: &[PortBinding]) -> Vec<Value> {
    listed(exposed, bindings)
        .map(|(port, binding)| match binding {
            Some(binding) => serde_json::json!({
                "IP": binding.host_ip.to_string(),
                "PrivatePort": port.number,
                "PublicPort": binding.host_port,
                "Type": port.protocol.as_str(),
            }),
            None => serde_json::json!({
                "PrivatePort": port.number,
                "Type": port.protocol.as_str(),
            }),
        })
        .collect()
}

/// The same ports as [`summary`], as short texts like the `PORTS` column of `docker ps`:
/// `0.0.0.0:8080->80/tcp`, `[::]:8080->80/tcp`, `443/tcp`. Unlike the `docker` CLI, it does
/// not merge consecutive ports into ranges.
#[must_use]
pub fn display(exposed: &BTreeMap<String, Value>, bindings: &[PortBinding]) -> Vec<String> {
    listed(exposed, bindings)
        .map(|(port, binding)| match binding {
            Some(binding) => format!(
                "{}->{port}",
                std::net::SocketAddr::new(binding.host_ip, binding.host_port)
            ),
            None => port.to_string(),
        })
        .collect()
}

/// The ports a container list shows: every binding, then the exposed ports without one.
fn listed<'a>(
    exposed: &'a BTreeMap<String, Value>,
    bindings: &'a [PortBinding],
) -> impl Iterator<Item = (Port, Option<&'a PortBinding>)> + 'a {
    let unbound = exposed
        .keys()
        .filter_map(|key| key.parse::<Port>().ok())
        .filter(|port| !bindings.iter().any(|b| b.port == *port))
        .map(|port| (port, None));
    bindings.iter().map(|b| (b.port, Some(b))).chain(unbound)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn map(value: Value) -> BTreeMap<String, Value> {
        serde_json::from_value(value).expect("map")
    }

    fn tcp(number: u16) -> Port {
        Port {
            number,
            protocol: Protocol::Tcp,
        }
    }

    #[test]
    fn parses_ports() {
        assert_eq!("80".parse::<Port>(), Ok(tcp(80)));
        assert_eq!("80/tcp".parse::<Port>(), Ok(tcp(80)));
        assert_eq!(
            "53/UDP".parse::<Port>(),
            Ok(Port {
                number: 53,
                protocol: Protocol::Udp
            })
        );
        assert!("0/tcp".parse::<Port>().is_err());
        assert!("x/tcp".parse::<Port>().is_err());
        assert!("70000".parse::<Port>().is_err());
        assert!("80/icmp".parse::<Port>().is_err());
        assert!("80/sctp".parse::<Port>().unwrap_err().contains("SCTP"));
        assert_eq!(tcp(80).to_string(), "80/tcp");
    }

    #[test]
    fn parses_what_the_cli_sends() {
        // docker run -p 8080:80 -p 127.0.0.1::443 -p 5353:53/udp -p 9000-9001:90 -p [::1]:81:81
        let bindings = map(json!({
            "80/tcp": [{"HostIp": "", "HostPort": "8080"}],
            "443/tcp": [{"HostIp": "127.0.0.1", "HostPort": ""}],
            "53/udp": [{"HostIp": "", "HostPort": "5353"}],
            "90/tcp": [{"HostIp": "", "HostPort": "9000-9001"}],
            "81/tcp": [{"HostIp": "::1", "HostPort": "81"}],
            "82/tcp": null,
        }));
        let requests = requests(&bindings, &BTreeMap::new(), false).expect("valid");
        let find = |port: &str| {
            let port: Port = port.parse().expect("port");
            *requests.iter().find(|r| r.port == port).expect("request")
        };
        assert_eq!(find("80").host_ports, Some((8080, 8080)));
        assert_eq!(find("80").host_ip, None);
        assert_eq!(find("443").host_ip, Some("127.0.0.1".parse().expect("ip")));
        assert_eq!(find("443").host_ports, None);
        assert_eq!(find("53/udp").host_ports, Some((5353, 5353)));
        assert_eq!(find("90").host_ports, Some((9000, 9001)));
        assert_eq!(find("81").host_ip, Some("::1".parse().expect("ip")));
        assert_eq!(requests.len(), 5, "null publishes nothing");
    }

    #[test]
    fn publish_all_adds_unbound_exposed_ports() {
        let bindings = map(json!({"80/tcp": [{"HostPort": "8080"}]}));
        let exposed = map(json!({"80/tcp": {}, "443/tcp": {}, "53/udp": {}}));
        let requests = requests(&bindings, &exposed, true).expect("valid");
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .filter(|r| r.port != tcp(80))
                .all(|r| r.host_ports.is_none())
        );
        let none = super::requests(&BTreeMap::new(), &exposed, false).expect("valid");
        assert_eq!(none, Vec::<PortRequest>::new());
    }

    #[test]
    fn rejects_bad_bindings() {
        for bindings in [
            json!({"80/tcp": [{"HostPort": "x"}]}),
            json!({"80/tcp": [{"HostPort": "9-8"}]}),
            json!({"80/tcp": [{"HostPort": "0-8"}]}),
            json!({"80/tcp": [{"HostIp": "localhost", "HostPort": "80"}]}),
            json!({"80/tcp": {"HostPort": "80"}}),
            json!({"80/sctp": [{"HostPort": "80"}]}),
        ] {
            assert!(
                requests(&map(bindings.clone()), &BTreeMap::new(), false).is_err(),
                "{bindings}"
            );
        }
        assert_eq!(parse_host_ip(""), Ok(None));
        assert_eq!(
            parse_host_ip("0.0.0.0"),
            Ok(Some("0.0.0.0".parse().expect("ip")))
        );
        assert_eq!(parse_host_ip("::"), Ok(Some("::".parse().expect("ip"))));
        assert_eq!(parse_host_ip("[::1]"), Ok(Some("::1".parse().expect("ip"))));
        assert_eq!(parse_host_ports("0"), Ok(None));
    }

    #[test]
    fn settings_and_summary_like_docker() {
        let exposed = map(json!({"80/tcp": {}, "443/tcp": {}}));
        let bindings = [
            PortBinding {
                port: tcp(80),
                host_ip: "0.0.0.0".parse().expect("ip"),
                host_port: 8080,
            },
            PortBinding {
                port: tcp(80),
                host_ip: "::".parse().expect("ip"),
                host_port: 8080,
            },
        ];
        assert_eq!(
            settings(&exposed, &bindings),
            json!({
                "80/tcp": [
                    {"HostIp": "0.0.0.0", "HostPort": "8080"},
                    {"HostIp": "::", "HostPort": "8080"},
                ],
                "443/tcp": null,
            })
        );
        assert_eq!(
            summary(&exposed, &bindings),
            [
                json!({"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}),
                json!({"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}),
                json!({"PrivatePort": 443, "Type": "tcp"}),
            ]
        );
        assert_eq!(
            display(&exposed, &bindings),
            ["0.0.0.0:8080->80/tcp", "[::]:8080->80/tcp", "443/tcp"]
        );
        let udp = PortBinding {
            port: Port {
                number: 53,
                protocol: Protocol::Udp,
            },
            host_ip: "127.0.0.1".parse().expect("ip"),
            host_port: 5353,
        };
        assert_eq!(
            display(&BTreeMap::new(), &[udp]),
            ["127.0.0.1:5353->53/udp"]
        );
        assert_eq!(
            host_addresses(&PortRequest {
                port: tcp(80),
                host_ip: None,
                host_ports: None
            })
            .len(),
            2
        );
    }
}
