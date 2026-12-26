//! Legacy links (`docker run --link name[:alias]`) on the default bridge network, as Moby keeps
//! them (`daemon/links.go`, `daemon/links/links.go`).
//!
//! A link gives the linking container (the parent) three things: the name `/parent/alias` for
//! the linked container (the child), shown in `docker ps` and usable wherever a container name
//! is; a line for the child in its `/etc/hosts`; and environment variables that describe the
//! child's address, exposed ports and environment. On user-defined networks links are only
//! names in the embedded DNS and none of this applies.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;

use serde_json::Value;

/// One link of a parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    /// The child's ID. The child may be gone: Moby keeps the link of a removed container, and
    /// the parent then fails to start.
    pub child: String,
    /// The child's name (with `/`) when the link was made, or when the child was removed.
    pub child_name: String,
}

/// The links of every container (Moby's `linkIndex`): parent ID → alias → child.
#[derive(Debug, Default)]
pub(crate) struct LinkIndex {
    children: HashMap<String, BTreeMap<String, Link>>,
}

impl LinkIndex {
    /// Adds (or replaces) the link `alias` of `parent`.
    pub(crate) fn link(&mut self, parent: &str, alias: &str, link: Link) {
        self.children
            .entry(parent.to_owned())
            .or_default()
            .insert(alias.to_owned(), link);
    }

    /// Removes the link `alias` of `parent`.
    pub(crate) fn unlink(&mut self, parent: &str, alias: &str) -> Option<Link> {
        let links = self.children.get_mut(parent)?;
        let link = links.remove(alias);
        if links.is_empty() {
            self.children.remove(parent);
        }
        link
    }

    /// The links of `parent` by alias.
    pub(crate) fn children(&self, parent: &str) -> BTreeMap<String, Link> {
        self.children.get(parent).cloned().unwrap_or_default()
    }

    /// The containers that link to `child`, with the alias each uses.
    pub(crate) fn parents(&self, child: &str) -> Vec<(String, String)> {
        let mut parents: Vec<(String, String)> = self
            .children
            .iter()
            .flat_map(|(parent, links)| {
                links
                    .iter()
                    .filter(|(_, link)| link.child == child)
                    .map(|(alias, _)| (parent.clone(), alias.clone()))
            })
            .collect();
        parents.sort();
        parents
    }

    /// Forgets `container` as a parent and returns the aliases it had. Links to it stay, with
    /// the name it had last.
    pub(crate) fn delete(&mut self, container: &str, name: &str) -> Vec<String> {
        for link in self.children.values_mut().flat_map(BTreeMap::values_mut) {
            if link.child == container {
                name.clone_into(&mut link.child_name);
            }
        }
        self.children
            .remove(container)
            .map_or_else(Vec::new, |links| links.into_keys().collect())
    }
}

/// `opts.ParseLink`: the container a link names and its alias. A link read back from inspect
/// (`/name:/parent/alias`) gives the same pair as the `name:alias` it was made from.
pub(crate) fn parse(link: &str) -> Result<(&str, &str), String> {
    if link.is_empty() {
        return Err("empty string specified for links".to_owned());
    }
    let parts: Vec<&str> = link.split(':').collect();
    match parts.as_slice() {
        [name] => Ok((name, name)),
        [name, alias] => match name.strip_prefix('/') {
            Some(bare) => Ok((bare, alias.rsplit('/').next().unwrap_or(alias))),
            None => Ok((name, alias)),
        },
        _ => Err(format!("bad format for links: {link}")),
    }
}

/// The name a link reserves for the child: `/parent/alias` (`path.Join`).
pub(crate) fn full_name(parent_name: &str, alias: &str) -> String {
    format!("{}/{alias}", parent_name.trim_end_matches('/'))
}

/// A port key of `ExposedPorts` (`80/tcp`; the protocol defaults to `tcp`).
fn port_parts(port: &str) -> (&str, &str) {
    port.split_once('/').unwrap_or((port, "tcp"))
}

/// The variables a parent gets for the link `name` (`/parent/alias`) to a child at `child_ip`
/// with the environment `child_env` and the exposed ports `exposed` (Moby's `Link.ToEnv`).
pub(crate) fn env_vars(
    child_ip: Ipv4Addr,
    name: &str,
    child_env: &[String],
    exposed: &BTreeMap<String, Value>,
) -> Vec<String> {
    let alias = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .to_uppercase()
        .replace('-', "_");
    // `nat.Sort` with `withTCPPriority`: TCP first, then by protocol, each by port number.
    let mut ports: Vec<(&str, &str)> = exposed.keys().map(|port| port_parts(port)).collect();
    let number = |port: &str| port.parse::<u32>().unwrap_or(0);
    ports.sort_by(|a, b| {
        let tcp = |proto: &str| !proto.eq_ignore_ascii_case("tcp");
        (tcp(a.1), a.1.to_lowercase(), number(a.0)).cmp(&(
            tcp(b.1),
            b.1.to_lowercase(),
            number(b.0),
        ))
    });

    let mut env = Vec::new();
    let (mut start, mut end) = (("", ""), ("", ""));
    for (index, &(port, proto)) in ports.iter().enumerate() {
        if index == 0 {
            (start, end) = ((port, proto), (port, proto));
            env.push(format!("{alias}_PORT={proto}://{child_ip}:{port}"));
        }
        let prefix = format!("{alias}_PORT_{port}_{}", proto.to_uppercase());
        env.push(format!("{prefix}={proto}://{child_ip}:{port}"));
        env.push(format!("{prefix}_ADDR={child_ip}"));
        env.push(format!("{prefix}_PORT={port}"));
        env.push(format!("{prefix}_PROTO={proto}"));
        // Consecutive ports of one protocol form a range, reported once it ends.
        if number(port) == number(end.0) + 1 && proto.eq_ignore_ascii_case(start.1) {
            end = (port, proto);
            if index < ports.len() - 1 {
                continue;
            }
        }
        if end != start {
            let prefix = format!("{alias}_PORT_{}_{}", start.0, start.1.to_uppercase());
            env.push(format!(
                "{prefix}_START={}://{child_ip}:{}",
                start.1, start.0
            ));
            env.push(format!("{prefix}_PORT_START={}", start.0));
            env.push(format!("{prefix}_END={}://{child_ip}:{}", end.1, end.0));
            env.push(format!("{prefix}_PORT_END={}", end.0));
        }
        (start, end) = ((port, proto), (port, proto));
    }
    env.push(format!("{alias}_NAME={name}"));
    for var in child_env {
        let Some((key, value)) = var.split_once('=') else {
            continue;
        };
        // Set by image builds and of no use to the parent.
        if key == "HOME" || key == "PATH" {
            continue;
        }
        env.push(format!("{alias}_ENV_{key}={value}"));
    }
    env
}

/// The names of a child's line in the parent's `/etc/hosts` (Moby's `addLegacyLinks`): the
/// alias, the child's hostname and, unless it is the alias, the child's name.
pub(crate) fn hosts_names(alias: &str, child_hostname: &str, child_name: &str) -> String {
    let bare = child_name.trim_start_matches('/');
    let mut names = format!("{alias} {child_hostname}");
    if alias != bare {
        names.push(' ');
        names.push_str(bare);
    }
    names
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ports(keys: &[&str]) -> BTreeMap<String, Value> {
        keys.iter()
            .map(|&key| (key.to_owned(), json!({})))
            .collect()
    }

    const IP: Ipv4Addr = Ipv4Addr::new(172, 17, 0, 2);

    #[test]
    fn parses_links_like_moby() {
        assert_eq!(parse("db"), Ok(("db", "db")));
        assert_eq!(parse("db:alias"), Ok(("db", "alias")));
        // As inspect reports a link.
        assert_eq!(parse("/db:/web/alias"), Ok(("db", "alias")));
        assert_eq!(
            parse(""),
            Err("empty string specified for links".to_owned())
        );
        assert_eq!(
            parse("a:b:c"),
            Err("bad format for links: a:b:c".to_owned())
        );
    }

    /// Moby's `TestLinkNaming`, `TestLinkNew` and `TestLinkEnv`.
    #[test]
    fn variables_of_a_single_port() {
        let env = env_vars(
            IP,
            "/db/docker-1",
            &["PASSWORD=gordon".to_owned()],
            &ports(&["6379/tcp"]),
        );
        assert_eq!(
            env,
            [
                "DOCKER_1_PORT=tcp://172.17.0.2:6379",
                "DOCKER_1_PORT_6379_TCP=tcp://172.17.0.2:6379",
                "DOCKER_1_PORT_6379_TCP_ADDR=172.17.0.2",
                "DOCKER_1_PORT_6379_TCP_PORT=6379",
                "DOCKER_1_PORT_6379_TCP_PROTO=tcp",
                "DOCKER_1_NAME=/db/docker-1",
                "DOCKER_1_ENV_PASSWORD=gordon",
            ]
        );
    }

    /// Moby's `TestLinkMultipleEnv`: consecutive ports of one protocol form a range, reported on
    /// its first port; TCP comes first.
    #[test]
    fn variables_of_port_ranges() {
        let mut env = env_vars(
            Ipv4Addr::new(172, 0, 17, 2),
            "/db/docker",
            &["PASSWORD=gordon".to_owned()],
            &ports(&["6300/udp", "6379/tcp", "6380/tcp", "6381/tcp", "6382/udp"]),
        );
        assert_eq!(env[0], "DOCKER_PORT=tcp://172.0.17.2:6379");
        env.sort();
        assert_eq!(
            env,
            [
                "DOCKER_ENV_PASSWORD=gordon",
                "DOCKER_NAME=/db/docker",
                "DOCKER_PORT=tcp://172.0.17.2:6379",
                "DOCKER_PORT_6300_UDP=udp://172.0.17.2:6300",
                "DOCKER_PORT_6300_UDP_ADDR=172.0.17.2",
                "DOCKER_PORT_6300_UDP_PORT=6300",
                "DOCKER_PORT_6300_UDP_PROTO=udp",
                "DOCKER_PORT_6379_TCP=tcp://172.0.17.2:6379",
                "DOCKER_PORT_6379_TCP_ADDR=172.0.17.2",
                "DOCKER_PORT_6379_TCP_END=tcp://172.0.17.2:6381",
                "DOCKER_PORT_6379_TCP_PORT=6379",
                "DOCKER_PORT_6379_TCP_PORT_END=6381",
                "DOCKER_PORT_6379_TCP_PORT_START=6379",
                "DOCKER_PORT_6379_TCP_PROTO=tcp",
                "DOCKER_PORT_6379_TCP_START=tcp://172.0.17.2:6379",
                "DOCKER_PORT_6380_TCP=tcp://172.0.17.2:6380",
                "DOCKER_PORT_6380_TCP_ADDR=172.0.17.2",
                "DOCKER_PORT_6380_TCP_PORT=6380",
                "DOCKER_PORT_6380_TCP_PROTO=tcp",
                "DOCKER_PORT_6381_TCP=tcp://172.0.17.2:6381",
                "DOCKER_PORT_6381_TCP_ADDR=172.0.17.2",
                "DOCKER_PORT_6381_TCP_PORT=6381",
                "DOCKER_PORT_6381_TCP_PROTO=tcp",
                "DOCKER_PORT_6382_UDP=udp://172.0.17.2:6382",
                "DOCKER_PORT_6382_UDP_ADDR=172.0.17.2",
                "DOCKER_PORT_6382_UDP_PORT=6382",
                "DOCKER_PORT_6382_UDP_PROTO=udp",
            ]
        );
    }

    /// `TestLinksEnvs`: an empty value and one with `=` are kept, `HOME` and `PATH` are not.
    #[test]
    fn child_environment_is_prefixed() {
        let child = [
            "e1=",
            "e2=v2",
            "e3=v3=v3",
            "HOME=/root",
            "PATH=/bin",
            "bare",
        ];
        let env = env_vars(
            IP,
            "/second/first",
            &child.map(str::to_owned),
            &BTreeMap::new(),
        );
        assert_eq!(
            env,
            [
                "FIRST_NAME=/second/first",
                "FIRST_ENV_e1=",
                "FIRST_ENV_e2=v2",
                "FIRST_ENV_e3=v3=v3",
            ]
        );
    }

    #[test]
    fn hosts_names_skip_a_repeated_name() {
        assert_eq!(hosts_names("db", "0123456789ab", "/db"), "db 0123456789ab");
        assert_eq!(
            hosts_names("alias", "0123456789ab", "/db"),
            "alias 0123456789ab db"
        );
    }

    #[test]
    fn index_keeps_links_of_removed_children() {
        let mut index = LinkIndex::default();
        let link = |child: &str| Link {
            child: child.to_owned(),
            child_name: format!("/{child}"),
        };
        index.link("web", "db", link("db"));
        index.link("web", "cache", link("cache"));
        index.link("api", "store", link("db"));
        assert_eq!(
            index.parents("db"),
            [
                ("api".to_owned(), "store".to_owned()),
                ("web".to_owned(), "db".to_owned())
            ]
        );
        // The child is removed under another name: its parents keep the link.
        assert_eq!(index.delete("db", "/renamed"), Vec::<String>::new());
        assert_eq!(index.children("web")["db"].child_name, "/renamed");
        // A removed parent gives its aliases back.
        assert_eq!(index.delete("web", "/web"), ["cache", "db"]);
        assert!(index.children("web").is_empty());
        assert_eq!(
            index.unlink("api", "store"),
            Some(link_named("db", "/renamed"))
        );
        assert_eq!(index.parents("db"), Vec::new());
    }

    fn link_named(child: &str, name: &str) -> Link {
        Link {
            child: child.to_owned(),
            child_name: name.to_owned(),
        }
    }
}
