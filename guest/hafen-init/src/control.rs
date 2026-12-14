//! Request handling for the vsock control channel (pure logic, no system calls).
//!
//! The event loop in `pid1` reads frames, passes each [`HostMessage`] to [`handle`] and sends
//! the reply back. Everything here is platform-independent, so it is tested on the host.

use std::time::Duration;

use hafen_guest_api::PROTOCOL_VERSION;
use hafen_guest_api::v1::{
    Error, ErrorCode, GetInfoResponse, GuestMessage, Hello, HostMessage, PingResponse, Response,
    ShutdownResponse, guest_message, host_message, request, response,
};

use crate::shutdown::ShutdownPlan;

/// Version of `hafen-init`, reported in `Hello` and `GetInfo`.
pub const INIT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Facts about the running guest, collected only when a request needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestInfo {
    /// Kernel release (`uname -r`).
    pub kernel_release: String,
    /// Time since the kernel booted.
    pub uptime: Duration,
}

/// Result of handling one message from the host.
#[derive(Debug, Clone, PartialEq)]
pub struct Handled {
    /// Message to send back.
    pub reply: GuestMessage,
    /// Set when the host asked for a shutdown: start it after `reply` has been sent.
    pub shutdown: Option<ShutdownPlan>,
}

/// The first frame the guest sends on every new connection.
#[must_use]
pub fn hello() -> GuestMessage {
    GuestMessage {
        message: Some(guest_message::Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            init_version: INIT_VERSION.to_owned(),
        })),
    }
}

/// Handles one message from the host.
///
/// Returns `None` for messages that carry no request (an envelope variant from a newer host):
/// there is no request id to answer, so they are ignored.
pub fn handle(message: HostMessage, info: impl FnOnce() -> GuestInfo) -> Option<Handled> {
    let host_message::Message::Request(request) = message.message?;
    let id = request.id;
    let (kind, shutdown) = match request.kind {
        Some(request::Kind::Ping(_)) => (response::Kind::Ping(PingResponse {}), None),
        Some(request::Kind::GetInfo(_)) => {
            let info = info();
            let uptime_ms = u64::try_from(info.uptime.as_millis()).unwrap_or(u64::MAX);
            (
                response::Kind::GetInfo(GetInfoResponse {
                    init_version: INIT_VERSION.to_owned(),
                    kernel_release: info.kernel_release,
                    uptime_ms,
                }),
                None,
            )
        }
        Some(request::Kind::Shutdown(shutdown)) => (
            response::Kind::Shutdown(ShutdownResponse {}),
            Some(ShutdownPlan::from_request(&shutdown)),
        ),
        None => (
            error(
                ErrorCode::Unsupported,
                "unknown request kind (host is newer than this guest)",
            ),
            None,
        ),
    };
    Some(Handled {
        reply: GuestMessage {
            message: Some(guest_message::Message::Response(Response {
                id,
                kind: Some(kind),
            })),
        },
        shutdown,
    })
}

fn error(code: ErrorCode, message: &str) -> response::Kind {
    response::Kind::Error(Error {
        code: code.into(),
        message: message.to_owned(),
    })
}

/// Parses `/proc/uptime` ("12345.67 54321.00") into the time since boot.
#[must_use]
pub fn parse_proc_uptime(content: &str) -> Option<Duration> {
    let seconds: f64 = content.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::{
        GetInfoRequest, PingRequest, Request, ShutdownAction, ShutdownRequest,
    };

    use super::*;
    use crate::shutdown::{DEFAULT_GRACE_PERIOD, PowerAction};

    fn request(id: u64, kind: Option<request::Kind>) -> HostMessage {
        HostMessage {
            message: Some(host_message::Message::Request(Request { id, kind })),
        }
    }

    fn info() -> GuestInfo {
        GuestInfo {
            kernel_release: "6.12.1-hafen".into(),
            uptime: Duration::from_millis(1234),
        }
    }

    fn no_info() -> GuestInfo {
        panic!("info must only be collected for GetInfo")
    }

    fn response_kind(handled: &Handled, id: u64) -> &response::Kind {
        let Some(guest_message::Message::Response(response)) = &handled.reply.message else {
            panic!("expected a response, got {:?}", handled.reply);
        };
        assert_eq!(response.id, id);
        response.kind.as_ref().expect("response kind")
    }

    #[test]
    fn hello_announces_protocol_and_init_version() {
        let Some(guest_message::Message::Hello(hello)) = hello().message else {
            panic!("expected hello");
        };
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
        assert_eq!(hello.init_version, INIT_VERSION);
    }

    #[test]
    fn ping_is_answered_with_the_same_id() {
        let handled = handle(
            request(42, Some(request::Kind::Ping(PingRequest {}))),
            no_info,
        )
        .expect("reply");
        assert_eq!(
            response_kind(&handled, 42),
            &response::Kind::Ping(PingResponse {})
        );
        assert_eq!(handled.shutdown, None);
    }

    #[test]
    fn get_info_reports_kernel_and_uptime() {
        let handled = handle(
            request(1, Some(request::Kind::GetInfo(GetInfoRequest {}))),
            info,
        )
        .expect("reply");
        assert_eq!(
            response_kind(&handled, 1),
            &response::Kind::GetInfo(GetInfoResponse {
                init_version: INIT_VERSION.into(),
                kernel_release: "6.12.1-hafen".into(),
                uptime_ms: 1234,
            })
        );
    }

    #[test]
    fn shutdown_replies_first_and_returns_a_plan() {
        let shutdown = ShutdownRequest {
            action: ShutdownAction::Reboot.into(),
            grace_period_ms: 0,
        };
        let handled =
            handle(request(9, Some(request::Kind::Shutdown(shutdown))), no_info).expect("reply");
        assert_eq!(
            response_kind(&handled, 9),
            &response::Kind::Shutdown(ShutdownResponse {})
        );
        assert_eq!(
            handled.shutdown,
            Some(ShutdownPlan {
                action: PowerAction::Reboot,
                grace_period: DEFAULT_GRACE_PERIOD,
            })
        );
    }

    #[test]
    fn unknown_request_kind_is_unsupported() {
        let handled = handle(request(5, None), no_info).expect("reply");
        let response::Kind::Error(error) = response_kind(&handled, 5) else {
            panic!("expected an error");
        };
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert_eq!(handled.shutdown, None);
    }

    #[test]
    fn message_without_request_is_ignored() {
        assert_eq!(handle(HostMessage::default(), no_info), None);
    }

    #[test]
    fn parses_proc_uptime() {
        assert_eq!(
            parse_proc_uptime("12.50 40.00\n"),
            Some(Duration::from_millis(12_500))
        );
        assert_eq!(parse_proc_uptime(""), None);
        assert_eq!(parse_proc_uptime("abc 1.0"), None);
        assert_eq!(parse_proc_uptime("-1.0 1.0"), None);
    }
}
