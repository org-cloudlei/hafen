//! The XPC transport: the helper's listener and the client `hafend` uses.
//!
//! Only the C XPC API is used (`<xpc/xpc.h>`, part of libSystem): a Mach service listener in the
//! helper, a connection to it in the client. Both sides pin the other's code signature with
//! `xpc_connection_set_peer_code_signing_requirement` (macOS 12+): the helper serves only a client
//! that satisfies its client requirement, and the client talks only to a helper that satisfies
//! the helper requirement. Messages are flat dictionaries ([`hafen_net::protocol`]).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use block2::RcBlock;
use hafen_net::protocol::{self, ProtocolError, Reply, Request, Value};

use crate::server::{ClientId, RouteTable, Server};

#[allow(non_camel_case_types, reason = "C type names of <xpc/xpc.h>")]
type xpc_object_t = *mut c_void;

#[repr(C)]
struct Opaque {
    _private: [u8; 0],
}

/// `XPC_CONNECTION_MACH_SERVICE_LISTENER`.
const MACH_SERVICE_LISTENER: u64 = 1;
/// `XPC_CONNECTION_MACH_SERVICE_PRIVILEGED`: look the service up in the system domain.
const MACH_SERVICE_PRIVILEGED: u64 = 1 << 1;

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    static _xpc_type_connection: Opaque;
    static _xpc_type_dictionary: Opaque;
    static _xpc_type_error: Opaque;
    static _xpc_type_string: Opaque;
    static _xpc_type_uint64: Opaque;
    static _xpc_error_connection_invalid: Opaque;
    static _xpc_error_connection_interrupted: Opaque;
    static _xpc_error_peer_code_signing_requirement: Opaque;

    fn xpc_get_type(object: xpc_object_t) -> *const Opaque;
    fn xpc_retain(object: xpc_object_t) -> xpc_object_t;
    fn xpc_release(object: xpc_object_t);

    fn xpc_connection_create(name: *const c_char, queue: *mut c_void) -> xpc_object_t;
    fn xpc_connection_create_mach_service(
        name: *const c_char,
        queue: *mut c_void,
        flags: u64,
    ) -> xpc_object_t;
    fn xpc_connection_create_from_endpoint(endpoint: xpc_object_t) -> xpc_object_t;
    fn xpc_endpoint_create(connection: xpc_object_t) -> xpc_object_t;
    fn xpc_connection_set_event_handler(connection: xpc_object_t, handler: *mut c_void);
    fn xpc_connection_set_peer_code_signing_requirement(
        connection: xpc_object_t,
        requirement: *const c_char,
    ) -> c_int;
    fn xpc_connection_resume(connection: xpc_object_t);
    fn xpc_connection_cancel(connection: xpc_object_t);
    fn xpc_connection_send_message(connection: xpc_object_t, message: xpc_object_t);
    fn xpc_connection_send_message_with_reply_sync(
        connection: xpc_object_t,
        message: xpc_object_t,
    ) -> xpc_object_t;
    fn xpc_connection_get_euid(connection: xpc_object_t) -> u32;
    fn xpc_connection_get_pid(connection: xpc_object_t) -> i32;

    fn xpc_dictionary_create(
        keys: *const *const c_char,
        values: *const xpc_object_t,
        count: usize,
    ) -> xpc_object_t;
    fn xpc_dictionary_create_reply(original: xpc_object_t) -> xpc_object_t;
    fn xpc_dictionary_get_value(dictionary: xpc_object_t, key: *const c_char) -> xpc_object_t;
    fn xpc_dictionary_set_string(
        dictionary: xpc_object_t,
        key: *const c_char,
        value: *const c_char,
    );
    fn xpc_dictionary_set_uint64(dictionary: xpc_object_t, key: *const c_char, value: u64);
    fn xpc_string_get_string_ptr(object: xpc_object_t) -> *const c_char;
    fn xpc_string_get_length(object: xpc_object_t) -> usize;
    fn xpc_uint64_get_value(object: xpc_object_t) -> u64;
}

fn is(object: xpc_object_t, kind: &Opaque) -> bool {
    // SAFETY: `object` is a live XPC object; `xpc_get_type` only reads its class.
    !object.is_null() && std::ptr::eq(unsafe { xpc_get_type(object) }, kind)
}

/// An owned reference to an XPC object (released on drop). XPC objects are reference counted
/// and thread-safe.
struct Object(xpc_object_t);

// SAFETY: XPC objects may be retained, released and used from any thread.
unsafe impl Send for Object {}
// SAFETY: as above; XPC serializes access to a connection internally.
unsafe impl Sync for Object {}

impl Object {
    /// Takes ownership of a +1 reference; `None` for null.
    fn owned(object: xpc_object_t) -> Option<Self> {
        (!object.is_null()).then_some(Self(object))
    }

    /// Retains a borrowed (+0) reference.
    fn retained(object: xpc_object_t) -> Self {
        // SAFETY: `object` is a live XPC object; retaining it gives us our own reference.
        Self(unsafe { xpc_retain(object) })
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { xpc_release(self.0) };
    }
}

/// Errors of the XPC layer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum XpcError {
    #[error("invalid code signing requirement `{0}`")]
    Requirement(String),
    #[error("the helper is not available ({0})")]
    Unavailable(&'static str),
    #[error("the helper's code signature does not satisfy the requirement")]
    PeerRequirement,
    #[error("malformed reply: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("the helper refused: {0}")]
    Refused(String),
    #[error("cannot create an XPC object")]
    Create,
}

fn set_requirement(connection: xpc_object_t, requirement: &str) -> Result<(), XpcError> {
    let text = CString::new(requirement).map_err(|_| XpcError::Requirement(requirement.into()))?;
    // SAFETY: `connection` is live and not yet resumed; `text` is a NUL-terminated string the
    // call copies.
    let rc = unsafe { xpc_connection_set_peer_code_signing_requirement(connection, text.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(XpcError::Requirement(requirement.into()))
    }
}

/// Disposes of a connection that was never resumed: XPC traps when the last reference to a
/// suspended connection is released, so it is resumed (with a handler that ignores everything)
/// and cancelled first.
#[expect(
    clippy::needless_pass_by_value,
    reason = "takes the last reference on purpose"
)]
fn discard(connection: Object) {
    set_handler(connection.0, |_event| {});
    // SAFETY: live, suspended connection with a handler; cancelling it right after resuming
    // delivers nothing but `XPC_ERROR_CONNECTION_INVALID` to the no-op handler.
    unsafe {
        xpc_connection_resume(connection.0);
        xpc_connection_cancel(connection.0);
    }
}

fn set_handler(connection: xpc_object_t, handler: impl Fn(xpc_object_t) + 'static) {
    let block = RcBlock::new(move |event: *mut c_void| handler(event));
    // SAFETY: `connection` is live and not yet resumed; XPC copies (retains) the block, so our
    // `RcBlock` may go out of scope afterwards.
    unsafe {
        xpc_connection_set_event_handler(connection, std::ptr::from_ref(&*block).cast_mut().cast());
    }
}

/// Reads one field of a message dictionary.
fn field(dictionary: xpc_object_t, key: &str) -> Option<Value> {
    let key = CString::new(key).ok()?;
    // SAFETY: `dictionary` is a live dictionary; the value is borrowed (+0) and only read here.
    let value = unsafe { xpc_dictionary_get_value(dictionary, key.as_ptr()) };
    if is(value, type_string()) {
        // SAFETY: `value` is a string object; pointer and length describe its bytes.
        let (ptr, len) = unsafe {
            (
                xpc_string_get_string_ptr(value),
                xpc_string_get_length(value),
            )
        };
        if ptr.is_null() || len > protocol::MAX_FIELD {
            return None;
        }
        // SAFETY: XPC strings are NUL-terminated C strings of `len` bytes.
        let text = unsafe { CStr::from_ptr(ptr) };
        return text.to_str().ok().map(|s| Value::Str(s.to_owned()));
    }
    if is(value, type_uint64()) {
        // SAFETY: `value` is a uint64 object.
        return Some(Value::U64(unsafe { xpc_uint64_get_value(value) }));
    }
    None
}

// Accessors for libxpc's type and error statics.
fn type_string() -> &'static Opaque {
    // SAFETY: an immutable static exported by libxpc.
    unsafe { &_xpc_type_string }
}
fn type_uint64() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_type_uint64 }
}
fn type_dictionary() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_type_dictionary }
}
fn type_error() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_type_error }
}
fn type_connection() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_type_connection }
}
fn error_is(event: xpc_object_t, error: &'static Opaque) -> bool {
    std::ptr::eq(event.cast_const().cast::<Opaque>(), error)
}
fn connection_invalid() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_error_connection_invalid }
}
fn connection_interrupted() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_error_connection_interrupted }
}
fn peer_requirement() -> &'static Opaque {
    // SAFETY: as above.
    unsafe { &_xpc_error_peer_code_signing_requirement }
}

/// Writes `fields` into `dictionary`.
fn fill(dictionary: xpc_object_t, fields: &[(&'static str, Value)]) {
    for (key, value) in fields {
        let Ok(key) = CString::new(*key) else {
            continue;
        };
        match value {
            Value::Str(text) => {
                // Interior NULs cannot be sent; such a value is dropped and fails decoding.
                if let Ok(text) = CString::new(text.as_str()) {
                    // SAFETY: live dictionary, NUL-terminated key and value (copied by XPC).
                    unsafe { xpc_dictionary_set_string(dictionary, key.as_ptr(), text.as_ptr()) };
                }
            }
            // SAFETY: live dictionary, NUL-terminated key.
            Value::U64(n) => unsafe { xpc_dictionary_set_uint64(dictionary, key.as_ptr(), *n) },
        }
    }
}

/// What the listener tells its owner.
pub trait Events: Send + Sync + 'static {
    /// The last client is gone (the `serve` command exits then; launchd starts it again on the
    /// next connection).
    fn idle(&self) {}
}

impl Events for () {}

/// A listening XPC connection serving a [`Server`].
pub struct Listener {
    connection: Object,
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener").finish_non_exhaustive()
    }
}

impl Listener {
    /// Listens on the launchd Mach service `name` (it must be in the helper's launchd plist).
    ///
    /// # Errors
    ///
    /// If the requirement is invalid or the listener cannot be created.
    pub fn mach_service<T: RouteTable>(
        name: &str,
        client_requirement: &str,
        server: Arc<Server<T>>,
        events: Arc<dyn Events>,
    ) -> Result<Self, XpcError> {
        let name = CString::new(name).map_err(|_| XpcError::Create)?;
        // SAFETY: NUL-terminated name; null queue = XPC's default target queue.
        let connection = unsafe {
            xpc_connection_create_mach_service(
                name.as_ptr(),
                std::ptr::null_mut(),
                MACH_SERVICE_LISTENER,
            )
        };
        Self::start(
            Object::owned(connection).ok_or(XpcError::Create)?,
            client_requirement,
            server,
            events,
        )
    }

    /// An anonymous listener (in-process tests): connect with [`Listener::connect`].
    ///
    /// # Errors
    ///
    /// As [`Listener::mach_service`].
    pub fn anonymous<T: RouteTable>(
        client_requirement: &str,
        server: Arc<Server<T>>,
    ) -> Result<Self, XpcError> {
        // SAFETY: a null name creates an anonymous listener.
        let connection = unsafe { xpc_connection_create(std::ptr::null(), std::ptr::null_mut()) };
        Self::start(
            Object::owned(connection).ok_or(XpcError::Create)?,
            client_requirement,
            server,
            Arc::new(()),
        )
    }

    fn start<T: RouteTable>(
        connection: Object,
        client_requirement: &str,
        server: Arc<Server<T>>,
        events: Arc<dyn Events>,
    ) -> Result<Self, XpcError> {
        // On the listener too: fails early on a malformed requirement, and the listener drops
        // requests of peers that do not satisfy it.
        if let Err(error) = set_requirement(connection.0, client_requirement) {
            discard(connection);
            return Err(error);
        }
        let requirement: Arc<str> = Arc::from(client_requirement);
        let next_id = Arc::new(AtomicU64::new(1));
        set_handler(connection.0, move |event| {
            if is(event, type_connection()) {
                accept(
                    Object::retained(event),
                    next_id.fetch_add(1, Ordering::Relaxed),
                    &requirement,
                    Arc::clone(&server),
                    Arc::clone(&events),
                );
            } else if is(event, type_error()) && !error_is(event, connection_invalid()) {
                tracing::warn!("listener error");
            }
        });
        // SAFETY: handler set; starts delivering events.
        unsafe { xpc_connection_resume(connection.0) };
        Ok(Self { connection })
    }

    /// A client connection to this (anonymous) listener; `helper_requirement` pins the
    /// listener's code signature.
    ///
    /// # Errors
    ///
    /// If the endpoint or connection cannot be created or the requirement is invalid.
    pub fn connect(&self, helper_requirement: Option<&str>) -> Result<Client, XpcError> {
        // SAFETY: live listener connection.
        let endpoint = Object::owned(unsafe { xpc_endpoint_create(self.connection.0) })
            .ok_or(XpcError::Create)?;
        // SAFETY: live endpoint.
        let connection = unsafe { xpc_connection_create_from_endpoint(endpoint.0) };
        Client::start(
            Object::owned(connection).ok_or(XpcError::Create)?,
            helper_requirement,
        )
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: live connection; cancel stops event delivery, `Object` releases it.
        unsafe { xpc_connection_cancel(self.connection.0) };
    }
}

/// Sets up one peer connection: requirement, handler, resume.
fn accept<T: RouteTable>(
    peer: Object,
    client: ClientId,
    requirement: &str,
    server: Arc<Server<T>>,
    events: Arc<dyn Events>,
) {
    // SAFETY: live peer connection.
    let (pid, euid) = unsafe {
        (
            xpc_connection_get_pid(peer.0),
            xpc_connection_get_euid(peer.0),
        )
    };
    if let Err(error) = set_requirement(peer.0, requirement) {
        tracing::error!(%error, "cannot pin the client's code signature; refusing the client");
        discard(peer);
        return;
    }
    tracing::info!(client, pid, euid, "client connected");
    let peer = Arc::new(peer);
    let handler_peer = Arc::clone(&peer);
    set_handler(peer.0, move |event| {
        if is(event, type_dictionary()) {
            let request = Request::decode(|key| field(event, key));
            let answer = match request {
                Ok(request) => {
                    tracing::debug!(client, ?request, "request");
                    server.handle(client, request)
                }
                Err(error) => Err(error.to_string()),
            };
            // SAFETY: `event` is a message that expects a reply.
            if let Some(reply) = Object::owned(unsafe { xpc_dictionary_create_reply(event) }) {
                fill(reply.0, &protocol::encode_reply(&answer));
                // SAFETY: live peer and reply; XPC retains the message while sending.
                unsafe { xpc_connection_send_message(handler_peer.0, reply.0) };
            }
        } else if error_is(event, peer_requirement()) {
            tracing::warn!(
                client,
                pid,
                euid,
                "client does not satisfy the code signing requirement"
            );
            // SAFETY: live peer connection.
            unsafe { xpc_connection_cancel(handler_peer.0) };
        } else if error_is(event, connection_invalid()) {
            let remaining = server.disconnect(client);
            tracing::info!(client, remaining, "client gone; its routes are removed");
            if remaining == 0 {
                events.idle();
            }
        }
    });
    // SAFETY: handler and requirement set; the connection now receives messages.
    unsafe { xpc_connection_resume(peer.0) };
}

/// A connection to the helper.
pub struct Client {
    connection: Object,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    /// Connects to the installed helper's Mach service in the system domain. Connecting always
    /// succeeds; whether the helper is there shows at the first [`Client::call`].
    ///
    /// # Errors
    ///
    /// If `helper_requirement` is invalid.
    pub fn mach_service(name: &str, helper_requirement: Option<&str>) -> Result<Self, XpcError> {
        let name = CString::new(name).map_err(|_| XpcError::Create)?;
        // SAFETY: NUL-terminated name; null queue = default target queue.
        let connection = unsafe {
            xpc_connection_create_mach_service(
                name.as_ptr(),
                std::ptr::null_mut(),
                MACH_SERVICE_PRIVILEGED,
            )
        };
        Self::start(
            Object::owned(connection).ok_or(XpcError::Create)?,
            helper_requirement,
        )
    }

    fn start(connection: Object, helper_requirement: Option<&str>) -> Result<Self, XpcError> {
        if let Some(requirement) = helper_requirement
            && let Err(error) = set_requirement(connection.0, requirement)
        {
            discard(connection);
            return Err(error);
        }
        // Replies arrive through `send_message_with_reply_sync`; the handler only sees errors.
        set_handler(connection.0, |_event| {});
        // SAFETY: handler set.
        unsafe { xpc_connection_resume(connection.0) };
        Ok(Self { connection })
    }

    /// Sends `request` and waits for the reply (blocks: call it off async runtimes).
    ///
    /// # Errors
    ///
    /// [`XpcError::Unavailable`] if no helper answers (not installed, not approved, crashed),
    /// [`XpcError::PeerRequirement`] if it is not ours, [`XpcError::Refused`] with the helper's
    /// reason, [`XpcError::Protocol`] for a malformed reply.
    pub fn call(&self, request: &Request) -> Result<Reply, XpcError> {
        // SAFETY: an empty dictionary.
        let message =
            Object::owned(unsafe { xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0) })
                .ok_or(XpcError::Create)?;
        fill(message.0, &request.encode());
        // SAFETY: live connection and message; returns a +1 reply or error object.
        let reply = Object::owned(unsafe {
            xpc_connection_send_message_with_reply_sync(self.connection.0, message.0)
        })
        .ok_or(XpcError::Unavailable("no reply"))?;
        if is(reply.0, type_dictionary()) {
            return protocol::decode_reply(|key| field(reply.0, key))?.map_err(XpcError::Refused);
        }
        if error_is(reply.0, peer_requirement()) {
            return Err(XpcError::PeerRequirement);
        }
        if error_is(reply.0, connection_interrupted()) {
            return Err(XpcError::Unavailable("connection interrupted"));
        }
        Err(XpcError::Unavailable("connection invalid"))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // SAFETY: live connection. Cancelling it tells the helper to roll back our routes.
        unsafe { xpc_connection_cancel(self.connection.0) };
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use hafen_net::Ipv4Prefix;
    use hafen_net::policy::Interface;

    use super::*;
    use crate::server::MemoryTable;

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    fn server() -> Arc<Server<MemoryTable>> {
        Arc::new(Server::new(MemoryTable::new(vec![
            Interface {
                name: "en0".into(),
                address: Ipv4Addr::new(192, 168, 1, 23),
                prefix: 24,
            },
            Interface {
                name: "bridge100".into(),
                address: Ipv4Addr::new(192, 168, 64, 1),
                prefix: 24,
            },
        ])))
    }

    /// The code signing identifier of this test binary (linker-signed ad hoc).
    fn own_identifier() -> String {
        let exe = std::env::current_exe().expect("exe");
        let output = Command::new("codesign")
            .args(["-d", "--verbose=1"])
            .arg(&exe)
            .output()
            .expect("codesign");
        let text = String::from_utf8_lossy(&output.stderr);
        text.lines()
            .find_map(|l| l.strip_prefix("Identifier="))
            .expect("identifier")
            .to_owned()
    }

    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn serves_a_client_that_satisfies_the_requirement() {
        let requirement = format!("identifier \"{}\"", own_identifier());
        let server = server();
        let listener = Listener::anonymous(&requirement, Arc::clone(&server)).expect("listen");
        let client = listener.connect(Some(&requirement)).expect("connect");

        let reply = client
            .call(&Request::Sync {
                gateway: Ipv4Addr::new(192, 168, 64, 5),
                destinations: vec![p("172.17.0.0/16"), p("192.168.1.0/24"), p("8.8.8.0/24")],
            })
            .expect("sync");
        assert_eq!(reply.active, [p("172.17.0.0/16")]);
        assert_eq!(reply.rejected.len(), 2, "{:?}", reply.rejected);
        assert_eq!(server.table().marked().len(), 1);

        // A refused request comes back as the helper's reason.
        let refused = client.call(&Request::Sync {
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            destinations: vec![p("172.18.0.0/16")],
        });
        assert!(matches!(refused, Err(XpcError::Refused(ref why)) if why.contains("VM network")));

        assert_eq!(
            client.call(&Request::Status).expect("status").active,
            [p("172.17.0.0/16")]
        );

        // Dropping the client (hafend exits or crashes) rolls its routes back.
        drop(client);
        assert!(wait_until(|| server.table().marked().is_empty()));
    }

    #[test]
    fn refuses_a_client_that_does_not_satisfy_the_requirement() {
        let server = server();
        let listener = Listener::anonymous(
            "identifier \"dev.hafen.not-this-binary\" and anchor apple generic",
            Arc::clone(&server),
        )
        .expect("listen");
        let client = listener.connect(None).expect("connect");
        let result = client.call(&Request::Sync {
            gateway: Ipv4Addr::new(192, 168, 64, 5),
            destinations: vec![p("172.17.0.0/16")],
        });
        assert!(
            matches!(result, Err(XpcError::Unavailable(_))),
            "{result:?}"
        );
        assert_eq!(server.table().marked(), Vec::new());
    }

    #[test]
    fn the_client_refuses_a_helper_that_is_not_ours() {
        let requirement = format!("identifier \"{}\"", own_identifier());
        let server = server();
        let listener = Listener::anonymous(&requirement, Arc::clone(&server)).expect("listen");
        let client = listener
            .connect(Some(
                "identifier \"dev.hafen.helper\" and anchor apple generic",
            ))
            .expect("connect");
        let result = client.call(&Request::Status);
        assert_eq!(result, Err(XpcError::PeerRequirement));
    }

    #[test]
    fn rejects_invalid_requirements() {
        assert!(matches!(
            Listener::anonymous("this is not ( a requirement", server()),
            Err(XpcError::Requirement(_))
        ));
        let requirement = format!("identifier \"{}\"", own_identifier());
        let listener = Listener::anonymous(&requirement, server()).expect("listen");
        assert!(matches!(
            listener.connect(Some("also not ( valid")),
            Err(XpcError::Requirement(_))
        ));
    }

    #[test]
    fn a_missing_service_is_unavailable() {
        let client =
            Client::mach_service("dev.hafen.helper.test-not-installed", None).expect("client");
        assert!(matches!(
            client.call(&Request::Status),
            Err(XpcError::Unavailable(_))
        ));
    }
}
