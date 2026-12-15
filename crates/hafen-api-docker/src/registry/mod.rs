//! A minimal registry client for the calls containerd has no API for: listing a repository's
//! tags (`GET /v2/<name>/tags/list`, for `docker pull --all-tags`).
//!
//! **Where it runs.** The HTTP (requests, the token flow, pagination) is spoken here, on the
//! host, with hyper. The connections come from a [`Dialer`]; in `hafend` each one is a vsock
//! connection to `hafen-init`'s `REGISTRY_PORT`, which opens the TCP connection in the guest,
//! does TLS there (rustls, verified against the guest's CA bundle) and relays plaintext
//! ([`guest_handshake`]). So the registry sees the same client as containerd's pulls (the guest's
//! network, DNS, CA bundle and `--insecure-registry` settings), and `hafend` needs no TLS stack.
//!
//! **Credentials** (`X-Registry-Auth`, see [`Credentials`]) are only sent where Docker sends them
//! and never further:
//!
//! - registry credentials (Basic, or a token the registry's token server issued) only to the
//!   registry's own origin (scheme, host, port);
//! - username/password or an identity token only to the token server the registry's `Bearer`
//!   challenge names, and only over HTTPS (plain HTTP only if that server is itself an
//!   `--insecure-registry` or the registry's own origin);
//! - pagination `Link`s must stay on the registry's origin; a redirect to another origin is
//!   followed without credentials, and a redirect from HTTPS to HTTP is refused;
//! - only the registry's own origin may challenge: a `401` from a redirect target is refused,
//!   never answered with the registry's credentials or a token.

mod client;
pub mod headers;
pub mod url;

use std::future::Future;
use std::pin::Pin;

use hafen_guest_api::v1::{RegistryDial, RegistryDialed};
use hafen_guest_api::{HEADER_LEN, MAX_FRAME_LEN, encode_frame};
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub use self::client::{Client, RegistryError};
pub use crate::images::Credentials;

/// Where to connect: a host and port, over TLS (HTTPS) or plain TCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

/// A byte stream to a registry, plaintext on this side.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Stream for T {}

/// An open connection.
pub type Connection = Box<dyn Stream>;

/// Opens connections to registries.
pub trait Dialer: Send + Sync + 'static {
    /// A new connection to `target`; TLS (with certificate verification) if `target.tls`. The
    /// error text is shown to the client.
    fn dial(
        &self,
        target: Target,
    ) -> Pin<Box<dyn Future<Output = Result<Connection, String>> + Send + '_>>;
}

/// Asks `hafen-init` on a fresh `REGISTRY_PORT` connection to connect to `target`; returns the
/// stream once the guest is connected (and the TLS handshake done).
pub async fn guest_handshake<S>(mut stream: S, target: &Target) -> Result<S, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let dial = RegistryDial {
        host: target.host.clone(),
        port: u32::from(target.port),
        tls: target.tls,
    };
    let frame = encode_frame(&dial).map_err(|error| error.to_string())?;
    let io = |error: std::io::Error| format!("the guest's registry relay failed: {error}");
    stream.write_all(&frame).await.map_err(io)?;
    // Exactly one frame: whatever follows belongs to the registry.
    let mut header = [0; HEADER_LEN];
    stream.read_exact(&mut header).await.map_err(io)?;
    let len = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
    if len > MAX_FRAME_LEN {
        return Err(format!(
            "the guest's registry relay sent a {len}-byte frame"
        ));
    }
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload).await.map_err(io)?;
    let dialed = RegistryDialed::decode(payload.as_slice())
        .map_err(|error| format!("the guest's registry relay sent an invalid answer: {error}"))?;
    if dialed.error.is_empty() {
        Ok(stream)
    } else {
        Err(dialed.error)
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::FrameDecoder;
    use tokio::io::duplex;

    use super::*;

    #[tokio::test]
    async fn the_guest_handshake_sends_the_target_and_reads_one_answer() {
        let (host, mut guest) = duplex(1024);
        let target = Target {
            host: "registry-1.docker.io".into(),
            port: 443,
            tls: true,
        };
        let guest_side = tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let mut buf = [0; 256];
            let dial = loop {
                let n = guest.read(&mut buf).await.expect("read");
                decoder.push(&buf[..n]);
                if let Some(dial) = decoder.next_frame::<RegistryDial>().expect("frame") {
                    break dial;
                }
            };
            let mut answer = encode_frame(&RegistryDialed::default()).expect("frame");
            // The registry's first bytes right behind the answer stay in the stream.
            answer.extend_from_slice(b"HTTP/1.1");
            guest.write_all(&answer).await.expect("write");
            dial
        });
        let mut stream = guest_handshake(host, &target).await.expect("connected");
        let dial = guest_side.await.expect("guest");
        assert_eq!(
            (dial.host.as_str(), dial.port, dial.tls),
            ("registry-1.docker.io", 443, true)
        );
        let mut rest = [0; 8];
        stream.read_exact(&mut rest).await.expect("rest");
        assert_eq!(&rest, b"HTTP/1.1");
    }

    #[tokio::test]
    async fn the_guests_error_is_returned() {
        let (host, mut guest) = duplex(1024);
        tokio::spawn(async move {
            let mut buf = [0; 256];
            let _ = guest.read(&mut buf).await;
            let answer = encode_frame(&RegistryDialed {
                error: "cannot resolve nope.example".into(),
            })
            .expect("frame");
            guest.write_all(&answer).await.expect("write");
        });
        let target = Target {
            host: "nope.example".into(),
            port: 443,
            tls: true,
        };
        let error = guest_handshake(host, &target).await.err();
        assert_eq!(error.as_deref(), Some("cannot resolve nope.example"));
    }
}
