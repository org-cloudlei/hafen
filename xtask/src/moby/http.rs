//! A minimal HTTP/1.1 client for the Docker Engine API over a Unix socket or TCP.
//!
//! One request per connection (`Connection: close`), body read to the end. Used for the preflight
//! checks, the image preload and `/version`; the tests themselves talk to the engine on their own.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Unix(PathBuf),
    /// `host:port`
    Tcp(String),
}

impl Endpoint {
    /// Parses a `DOCKER_HOST` value: `unix:///path` or `tcp://host:port`.
    pub(crate) fn parse(host: &str) -> Result<Self> {
        if let Some(path) = host.strip_prefix("unix://") {
            if path.is_empty() {
                return Err(format!("`{host}`: empty socket path"));
            }
            Ok(Endpoint::Unix(PathBuf::from(path)))
        } else if let Some(addr) = host
            .strip_prefix("tcp://")
            .or_else(|| host.strip_prefix("http://"))
        {
            let addr = addr.trim_end_matches('/');
            if !addr.contains(':') {
                return Err(format!("`{host}`: needs a port"));
            }
            Ok(Endpoint::Tcp(addr.to_owned()))
        } else {
            Err(format!(
                "unsupported engine address `{host}` (unix:///path or tcp://host:port; TLS is not supported)"
            ))
        }
    }

    /// The address in `DOCKER_HOST` form.
    pub(crate) fn docker_host(&self) -> String {
        match self {
            Endpoint::Unix(path) => format!("unix://{}", path.display()),
            Endpoint::Tcp(addr) => format!("tcp://{addr}"),
        }
    }

    fn connect(&self, timeout: Duration) -> io::Result<Box<dyn Stream>> {
        match self {
            #[cfg(unix)]
            Endpoint::Unix(path) => {
                let stream = UnixStream::connect(path)?;
                stream.set_read_timeout(Some(timeout))?;
                Ok(Box::new(stream))
            }
            #[cfg(not(unix))]
            Endpoint::Unix(_) => Err(io::Error::other("Unix sockets need a Unix host")),
            Endpoint::Tcp(addr) => {
                let stream = TcpStream::connect(addr)?;
                stream.set_read_timeout(Some(timeout))?;
                Ok(Box::new(stream))
            }
        }
    }

    pub(crate) fn get(&self, path: &str) -> Result<Response> {
        self.request("GET", path, None, Duration::from_secs(60))
    }

    /// Sends a request; `body` is `(content type, file)` and is streamed from disk.
    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, &Path)>,
        timeout: Duration,
    ) -> Result<Response> {
        let fail = |e: io::Error| format!("{method} {path} on {}: {e}", self.docker_host());
        let mut stream = self.connect(timeout).map_err(fail)?;
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nUser-Agent: hafen-xtask\r\n"
        );
        let file = match body {
            Some((content_type, file)) => {
                let len = file.metadata().map_err(fail)?.len();
                let _ = write!(
                    head,
                    "Content-Type: {content_type}\r\nContent-Length: {len}\r\n"
                );
                Some(File::open(file).map_err(fail)?)
            }
            None => None,
        };
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).map_err(fail)?;
        if let Some(mut file) = file {
            io::copy(&mut file, &mut stream).map_err(fail)?;
        }
        stream.flush().map_err(fail)?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(fail)?;
        Response::parse(&raw).map_err(|e| format!("{method} {path}: {e}"))
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

impl Response {
    fn parse(raw: &[u8]) -> Result<Self> {
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("incomplete HTTP response")?;
        let head = std::str::from_utf8(&raw[..split]).map_err(|_| "response head is not UTF-8")?;
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or("invalid HTTP status line")?;
        let chunked = lines.any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.trim().eq_ignore_ascii_case("chunked")
            })
        });
        let body = &raw[split + 4..];
        let body = if chunked {
            dechunk(body)?
        } else {
            body.to_vec()
        };
        Ok(Response { status, body })
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Docker's answer to a route it does not know (as opposed to a missing object).
    pub(crate) fn is_unknown_route(&self) -> bool {
        self.status == 404
            && super::json::parse(&self.text())
                .is_ok_and(|v| v.str_or_empty("message") == "page not found")
    }
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated chunk")?;
        let size_text = std::str::from_utf8(&body[..line_end]).map_err(|_| "bad chunk size")?;
        let size_text = size_text.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size")?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk = body.get(..size).ok_or("truncated chunk")?;
        out.extend_from_slice(chunk);
        body = body.get(size + 2..).ok_or("truncated chunk")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_engine_addresses() {
        assert_eq!(
            Endpoint::parse("unix:///run/docker.sock").unwrap(),
            Endpoint::Unix("/run/docker.sock".into())
        );
        assert_eq!(
            Endpoint::parse("tcp://127.0.0.1:2375").unwrap(),
            Endpoint::Tcp("127.0.0.1:2375".into())
        );
        assert_eq!(
            Endpoint::parse("tcp://127.0.0.1:2375")
                .unwrap()
                .docker_host(),
            "tcp://127.0.0.1:2375"
        );
        for bad in ["ssh://host", "unix://", "tcp://host", "npipe:////./pipe/x"] {
            assert!(Endpoint::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_plain_and_chunked_responses() {
        let plain = b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\r\n{\"message\":\"page not found\"}\n";
        let response = Response::parse(plain).unwrap();
        assert_eq!(response.status, 404);
        assert!(response.is_unknown_route());
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;x=y\r\n world\r\n0\r\n\r\n";
        let response = Response::parse(chunked).unwrap();
        assert_eq!(response.text(), "hello world");
        assert!(!response.is_unknown_route());
        let missing_object = b"HTTP/1.1 404 Not Found\r\n\r\n{\"message\":\"No such image: x\"}";
        assert!(!Response::parse(missing_object).unwrap().is_unknown_route());
        assert!(Response::parse(b"HTTP/1.1 200 OK\r\n").is_err());
    }

    #[test]
    fn talks_to_a_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.ends_with(b"payload") {
                let n = conn.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
            }
            conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}")
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let dir = std::env::temp_dir().join(format!("xtask-http-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("body");
        std::fs::write(&file, "payload").unwrap();
        let endpoint = Endpoint::parse(&format!("tcp://{addr}")).unwrap();
        let response = endpoint
            .request(
                "POST",
                "/images/load",
                Some(("application/x-tar", &file)),
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.text(), "{\"ok\":true}");
        let request = server.join().unwrap();
        assert!(
            request.starts_with("POST /images/load HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(request.contains("Content-Length: 7\r\n"), "{request}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
