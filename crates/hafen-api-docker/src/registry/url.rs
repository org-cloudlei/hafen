//! The few URLs a registry conversation needs: the API endpoint, token realms, `Link` and
//! `Location` targets. Only `http` and `https`, no user info; enough to tell origins apart and to
//! resolve a reference against the URL it came from.

use std::fmt;

/// An absolute `http(s)` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// `https`; `http` otherwise.
    pub tls: bool,
    /// DNS name or IP address, without brackets.
    pub host: String,
    pub port: u16,
    /// Path and query, starting with `/`; no fragment.
    pub path: String,
}

impl Url {
    /// Parses an absolute `http://` or `https://` URL.
    pub fn parse(s: &str) -> Result<Self, String> {
        let invalid = |why: &str| format!("invalid URL {s:?}: {why}");
        let (tls, rest) = if let Some(rest) = strip_prefix_ignore_case(s, "https://") {
            (true, rest)
        } else if let Some(rest) = strip_prefix_ignore_case(s, "http://") {
            (false, rest)
        } else {
            return Err(invalid("not http or https"));
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.contains('@') {
            return Err(invalid("user information is not accepted"));
        }
        let (host, port) = split_host_port(authority).ok_or_else(|| invalid("bad host"))?;
        let port = match port {
            Some(port) => port,
            None if tls => 443,
            None => 80,
        };
        let path = path.split('#').next().unwrap_or_default();
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        if path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(invalid("bad path"));
        }
        Ok(Self {
            tls,
            host: host.to_ascii_lowercase(),
            port,
            path,
        })
    }

    /// The URL of `endpoint`'s origin with `path` (which starts with `/`).
    #[must_use]
    pub fn with_path(&self, path: &str) -> Self {
        Self {
            path: path.to_owned(),
            ..self.clone()
        }
    }

    /// Resolves `reference` (a `Link` or `Location` value) against this URL.
    pub fn join(&self, reference: &str) -> Result<Self, String> {
        let reference = reference.trim();
        if reference.contains("://") {
            return Self::parse(reference);
        }
        if let Some(rest) = reference.strip_prefix("//") {
            let scheme = if self.tls { "https" } else { "http" };
            return Self::parse(&format!("{scheme}://{rest}"));
        }
        let path = if reference.starts_with('/') {
            reference.to_owned()
        } else if reference.starts_with('?') {
            let base = self.path.split('?').next().unwrap_or("/");
            format!("{base}{reference}")
        } else {
            let base = self.path.split('?').next().unwrap_or("/");
            let dir = base.rsplit_once('/').map_or("", |(dir, _)| dir);
            format!("{dir}/{reference}")
        };
        Self::parse(&format!("{}{path}", self.origin()))
    }

    /// Same scheme, host and port: credentials for one may go to the other.
    #[must_use]
    pub fn same_origin(&self, other: &Self) -> bool {
        self.tls == other.tls && self.host == other.host && self.port == other.port
    }

    /// `host[:port]` as the `Host` header names it (the port only if not the default).
    #[must_use]
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// `scheme://authority`.
    #[must_use]
    pub fn origin(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}", self.authority())
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.origin(), self.path)
    }
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Splits `host[:port]` or `[v6][:port]`. `None` if the host is empty or invalid, or the port is
/// not a number other than 0.
pub(crate) fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            after => Some(after.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let valid = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'));
    if !valid {
        return None;
    }
    let port = match port {
        Some(port) => Some(port.parse::<u16>().ok().filter(|&p| p != 0)?),
        None => None,
    };
    Some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("valid URL")
    }

    #[test]
    fn parses_what_registries_send() {
        let u = url("https://auth.docker.io/token?service=registry.docker.io");
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (
                true,
                "auth.docker.io",
                443,
                "/token?service=registry.docker.io"
            )
        );
        let u = url("http://192.168.64.1:5000");
        assert_eq!((u.tls, u.port, u.path.as_str()), (false, 5000, "/"));
        let u = url("HTTPS://[fd00::1]:8443/v2/#frag");
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("fd00::1", 8443, "/v2/")
        );
        assert_eq!(u.authority(), "[fd00::1]:8443");
        for bad in [
            "ftp://x/",
            "https://user:pw@x/",
            "https:///v2",
            "https://x:0/",
            "https://x:99999/",
            "https://x y/",
            "https://x/a b",
            "x/y",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn joins_links_and_locations() {
        let base = url("https://r.example/v2/a/tags/list?n=2");
        assert_eq!(
            base.join("/v2/a/tags/list?last=b&n=2")
                .expect("valid")
                .to_string(),
            "https://r.example/v2/a/tags/list?last=b&n=2"
        );
        assert_eq!(
            base.join("?last=b").expect("valid").to_string(),
            "https://r.example/v2/a/tags/list?last=b"
        );
        assert_eq!(
            base.join("//other.example/x").expect("valid").to_string(),
            "https://other.example/x"
        );
        assert_eq!(
            base.join("http://r.example/x").expect("valid").to_string(),
            "http://r.example/x"
        );
    }

    #[test]
    fn origins() {
        let a = url("https://r.example/v2/");
        assert!(a.same_origin(&url("https://R.example:443/other")));
        assert!(!a.same_origin(&url("http://r.example/v2/")));
        assert!(!a.same_origin(&url("https://r.example:444/v2/")));
        assert!(!a.same_origin(&url("https://evil.example/v2/")));
        assert_eq!(url("http://h:80/").authority(), "h");
        assert_eq!(url("https://h:5000/").origin(), "https://h:5000");
    }
}
