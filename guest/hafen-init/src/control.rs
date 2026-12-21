//! Request handling for the vsock control channel (pure logic, no system calls).
//!
//! The event loop in `pid1` reads frames, passes each [`HostMessage`] to [`handle`] and sends
//! the reply back. Everything here is platform-independent, so it is tested on the host.

use std::net::IpAddr;
use std::time::Duration;

use hafen_guest_api::PROTOCOL_VERSION;
use hafen_guest_api::v1::{
    self, AddPortMappingsRequest, AddPortMappingsResponse, CopyUpRequest, CopyUpResponse,
    DataDiskStatus, Error, ErrorCode, GetInfoResponse, GuestMessage, Hello, HostMessage, IpFamily,
    ListPortMappingsResponse, ListProcessesRequest, ListProcessesResponse, MakeWorkdirRequest,
    MakeWorkdirResponse, MountSharesResponse, MountSubpathsRequest, MountSubpathsResponse,
    NotifyFileChangesResponse, PingResponse, PortProtocol, ReadRootfsFilesRequest,
    ReadRootfsFilesResponse, RemovePortMappingsRequest, RemovePortMappingsResponse, Response,
    RootfsFile, ServiceStatus, ShutdownResponse, UnmountSubpathsRequest, UnmountSubpathsResponse,
    UplinkStatus, WorkdirState, guest_message, host_message, request, response,
};

use crate::bridge::{NetError, NetSystem, Networking};
use crate::copyup;
use crate::network::Lease;
use crate::ports::{self, Family, Firewall, PortError, PortForwarding, Protocol, Selector};
use crate::procs;
use crate::rootfs::{self, ReadError};
use crate::shares::{Mounter, ShareError, Shares};
use crate::shutdown::ShutdownPlan;
use crate::stats;
use crate::subpath;
use crate::workdir;

/// Version of `hafen-init`, reported in `Hello` and `GetInfo`.
pub const INIT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Facts about the running guest, collected only when a request needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestInfo {
    /// Kernel release (`uname -r`).
    pub kernel_release: String,
    /// Time since the kernel booted.
    pub uptime: Duration,
    /// containerd's supervision state.
    pub containerd: ServiceStatus,
    /// What is mounted on `/var/lib`, and its usage.
    pub data_disk: DataDiskStatus,
    /// The uplink's lease, once DHCP configured it.
    pub uplink: Option<Lease>,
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
/// `info` is called only for `GetInfo`; port requests change `ports`, share requests `shares`,
/// network and sandbox requests `net`; `read_rootfs` reads the files of a checked
/// `ReadRootfsFiles` request ([`rootfs::read`] in the guest) and `copy_up` copies for a checked
/// `CopyUp` request (`copyup::copy`).
///
/// Returns `None` for messages that carry no request (an envelope variant from a newer host):
/// there is no request id to answer, so they are ignored.
pub fn handle(
    message: HostMessage,
    info: impl FnOnce() -> GuestInfo,
    ports: &mut PortForwarding<impl Firewall>,
    shares: &mut Shares<impl Mounter>,
    net: &mut Networking<impl NetSystem>,
    read_rootfs: impl FnOnce(&rootfs::Plan) -> Result<Vec<RootfsFile>, ReadError>,
    copy_up: impl FnOnce(&copyup::Plan) -> Result<bool, ReadError>,
) -> Option<Handled> {
    let host_message::Message::Request(request) = message.message?;
    let id = request.id;
    let (kind, shutdown) = match request.kind {
        Some(request::Kind::Ping(_)) => (response::Kind::Ping(PingResponse {}), None),
        Some(request::Kind::GetInfo(_)) => (get_info_kind(info()), None),
        Some(request::Kind::Shutdown(shutdown)) => (
            response::Kind::Shutdown(ShutdownResponse {}),
            Some(ShutdownPlan::from_request(&shutdown)),
        ),
        Some(request::Kind::AddPortMappings(add)) => (add_port_mappings(add, ports), None),
        Some(request::Kind::RemovePortMappings(remove)) => {
            (remove_port_mappings(&remove, ports), None)
        }
        Some(request::Kind::ListPortMappings(_)) => (
            response::Kind::ListPortMappings(ListPortMappingsResponse {
                mappings: ports.list().iter().map(to_wire).collect(),
            }),
            None,
        ),
        Some(request::Kind::MountShares(mount)) => (
            match shares.mount(&mount.shares) {
                Ok(()) => response::Kind::MountShares(MountSharesResponse {}),
                Err(share_error) => share_error_kind(&share_error),
            },
            None,
        ),
        Some(request::Kind::NotifyFileChanges(notify)) => (
            match shares.notify(&notify.paths) {
                Ok(done) => response::Kind::NotifyFileChanges(NotifyFileChangesResponse {
                    notified: done.notified,
                    skipped: done.skipped,
                }),
                Err(share_error) => share_error_kind(&share_error),
            },
            None,
        ),
        Some(request::Kind::ReadRootfsFiles(read)) => (read_rootfs_files(&read, read_rootfs), None),
        Some(request::Kind::CopyUp(copy)) => (copy_up_kind(&copy, copy_up), None),
        // The event loop answers these before it calls `handle`.
        Some(
            kind @ (request::Kind::MakeWorkdir(_)
            | request::Kind::ListProcesses(_)
            | request::Kind::ReadStats(_)
            | request::Kind::MountSubpaths(_)
            | request::Kind::UnmountSubpaths(_)),
        ) => (
            error(
                ErrorCode::Internal,
                &format!("{} reached the generic handler", kind_name(&kind)),
            ),
            None,
        ),
        Some(request::Kind::ConfigureNetworks(configure)) => (
            match net.configure_networks(&configure.networks) {
                Ok(()) => response::Kind::ConfigureNetworks(v1::ConfigureNetworksResponse {}),
                Err(net_error) => net_error_kind(&net_error),
            },
            None,
        ),
        Some(request::Kind::ConfigureSandbox(configure)) => (
            match configure.sandbox.as_ref().map(|s| net.configure_sandbox(s)) {
                None => error(ErrorCode::Invalid, "ConfigureSandbox without a sandbox"),
                Some(Ok(path)) => response::Kind::ConfigureSandbox(v1::ConfigureSandboxResponse {
                    network_namespace: path.unwrap_or_default(),
                }),
                Some(Err(net_error)) => net_error_kind(&net_error),
            },
            None,
        ),
        Some(request::Kind::RemoveSandbox(remove)) => (
            match net.remove_sandbox(&remove.id) {
                Ok(()) => response::Kind::RemoveSandbox(v1::RemoveSandboxResponse {}),
                Err(net_error) => net_error_kind(&net_error),
            },
            None,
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
        reply: reply(id, kind),
        shutdown,
    })
}

fn get_info_kind(info: GuestInfo) -> response::Kind {
    response::Kind::GetInfo(GetInfoResponse {
        init_version: INIT_VERSION.to_owned(),
        kernel_release: info.kernel_release,
        uptime_ms: u64::try_from(info.uptime.as_millis()).unwrap_or(u64::MAX),
        containerd: Some(info.containerd),
        data_disk: Some(info.data_disk),
        uplink: info
            .uplink
            .as_ref()
            .map(|lease| Box::new(uplink_status(lease))),
    })
}

/// The request names of the kinds the event loop answers itself.
fn kind_name(kind: &request::Kind) -> &'static str {
    match kind {
        request::Kind::MakeWorkdir(_) => "MakeWorkdir",
        request::Kind::ListProcesses(_) => "ListProcesses",
        request::Kind::ReadStats(_) => "ReadStats",
        request::Kind::MountSubpaths(_) => "MountSubpaths",
        request::Kind::UnmountSubpaths(_) => "UnmountSubpaths",
        _ => "request",
    }
}

pub(crate) fn reply(id: u64, kind: response::Kind) -> GuestMessage {
    GuestMessage {
        message: Some(guest_message::Message::Response(Response {
            id,
            kind: Some(kind),
        })),
    }
}

fn read_rootfs_files(
    request: &ReadRootfsFilesRequest,
    read: impl FnOnce(&rootfs::Plan) -> Result<Vec<RootfsFile>, ReadError>,
) -> response::Kind {
    let plan = match rootfs::plan(request) {
        Ok(plan) => plan,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match read(&plan) {
        Ok(files) => response::Kind::ReadRootfsFiles(ReadRootfsFilesResponse { files }),
        Err(too_large @ ReadError::TooLarge { .. }) => {
            error(ErrorCode::Invalid, &too_large.to_string())
        }
        Err(ReadError::System(message)) => error(ErrorCode::Internal, &message),
    }
}

pub(crate) fn copy_up_kind(
    request: &CopyUpRequest,
    copy: impl FnOnce(&copyup::Plan) -> Result<bool, ReadError>,
) -> response::Kind {
    let plan = match copyup::plan(request) {
        Ok(plan) => plan,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match copy(&plan) {
        Ok(copied) => response::Kind::CopyUp(CopyUpResponse { copied }),
        Err(failed) => error(ErrorCode::Internal, &failed.to_string()),
    }
}

/// Answers a `ListProcesses` request: checks it and calls `list` with the PIDs
/// (`procs::list` on `/proc` in the guest).
pub fn list_processes_kind(
    request: &ListProcessesRequest,
    list: impl FnOnce(&[u32]) -> ListProcessesResponse,
) -> response::Kind {
    match procs::plan(request) {
        Ok(pids) => response::Kind::ListProcesses(list(&pids)),
        Err(message) => error(ErrorCode::Invalid, &message),
    }
}

/// Answers a `ReadStats` request: checks it and reads the files with `read_file`
/// ([`stats::read_proc_file`] in the guest).
pub fn read_stats_kind(
    request: &v1::ReadStatsRequest,
    read_file: impl FnMut(&str) -> std::io::Result<Option<String>>,
) -> response::Kind {
    if let Err(message) = stats::check(request) {
        return error(ErrorCode::Invalid, &message);
    }
    match stats::answer(request, read_file) {
        Ok(answer) => response::Kind::ReadStats(answer),
        Err(message) => error(ErrorCode::Internal, &message),
    }
}

/// Answers a `MakeWorkdir` request: checks it and calls `make` with the plan
/// (`workdir::make` in the guest).
pub fn make_workdir_kind(
    request: &MakeWorkdirRequest,
    make: impl FnOnce(&workdir::Plan) -> Result<workdir::Outcome, ReadError>,
) -> response::Kind {
    let plan = match workdir::plan(request) {
        Ok(plan) => plan,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match make(&plan) {
        Ok(outcome) => response::Kind::MakeWorkdir(MakeWorkdirResponse {
            state: match outcome {
                workdir::Outcome::Exists => WorkdirState::Exists,
                workdir::Outcome::Created => WorkdirState::Created,
                workdir::Outcome::NotADirectory => WorkdirState::NotADirectory,
            }
            .into(),
        }),
        Err(failed) => error(ErrorCode::Internal, &failed.to_string()),
    }
}

/// Answers a `MountSubpaths` request: checks it and calls `mount` with the plan
/// (`subpath::mount` in the guest). A subpath the client got wrong is a `failure` in the
/// response, anything else an error.
pub fn mount_subpaths_kind(
    request: &MountSubpathsRequest,
    mount: impl FnOnce(&subpath::Plan) -> Result<(), subpath::Failure>,
) -> response::Kind {
    let plan = match subpath::plan(request) {
        Ok(plan) => plan,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match mount(&plan) {
        Ok(()) => response::Kind::MountSubpaths(MountSubpathsResponse { failure: None }),
        Err(subpath::Failure::Subpath(failure)) => {
            response::Kind::MountSubpaths(MountSubpathsResponse {
                failure: Some(failure),
            })
        }
        Err(subpath::Failure::System(message)) => error(ErrorCode::Internal, &message),
    }
}

/// What an `UnmountSubpaths` request unmounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmount<'a> {
    /// One container's mount points (`subpath::unmount` in the guest).
    Container(&'a str),
    /// Every container's (`subpath::unmount_all`).
    All,
}

/// Answers an `UnmountSubpaths` request with `unmount`.
pub fn unmount_subpaths_kind(
    request: &UnmountSubpathsRequest,
    unmount: impl FnOnce(Unmount<'_>) -> Result<(), String>,
) -> response::Kind {
    let what = if request.all {
        if !request.container_id.is_empty() {
            return error(
                ErrorCode::Invalid,
                "UnmountSubpaths for all names no container",
            );
        }
        Unmount::All
    } else {
        if let Err(message) = subpath::check_container_id(&request.container_id) {
            return error(ErrorCode::Invalid, &message);
        }
        Unmount::Container(&request.container_id)
    };
    match unmount(what) {
        Ok(()) => response::Kind::UnmountSubpaths(UnmountSubpathsResponse {}),
        Err(message) => error(ErrorCode::Internal, &message),
    }
}

fn add_port_mappings(
    add: AddPortMappingsRequest,
    ports: &mut PortForwarding<impl Firewall>,
) -> response::Kind {
    let requests = match add
        .mappings
        .into_iter()
        .map(from_wire)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(requests) => requests,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match ports.add(requests) {
        Ok(added) => response::Kind::AddPortMappings(AddPortMappingsResponse {
            mappings: added.iter().map(to_wire).collect(),
        }),
        Err(port_error) => port_error_kind(&port_error),
    }
}

fn remove_port_mappings(
    remove: &RemovePortMappingsRequest,
    ports: &mut PortForwarding<impl Firewall>,
) -> response::Kind {
    let selectors = match remove
        .keys
        .iter()
        .map(selector_from_wire)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(selectors) => selectors,
        Err(message) => return error(ErrorCode::Invalid, &message),
    };
    match ports.remove(&selectors, &remove.owner) {
        Ok(removed) => response::Kind::RemovePortMappings(RemovePortMappingsResponse {
            removed: removed.iter().map(to_wire).collect(),
        }),
        Err(port_error) => port_error_kind(&port_error),
    }
}

fn port_error_kind(port_error: &PortError) -> response::Kind {
    let code = match port_error {
        PortError::Invalid(_) => ErrorCode::Invalid,
        PortError::Conflict(_) => ErrorCode::Conflict,
        PortError::Firewall(_) => ErrorCode::Internal,
    };
    error(code, &port_error.to_string())
}

fn net_error_kind(net_error: &NetError) -> response::Kind {
    let code = match net_error {
        NetError::Invalid(_) => ErrorCode::Invalid,
        NetError::Conflict(_) => ErrorCode::Conflict,
        NetError::System(_) => ErrorCode::Internal,
    };
    error(code, &net_error.to_string())
}

/// The uplink's lease as `GetInfo` reports it.
fn uplink_status(lease: &Lease) -> UplinkStatus {
    UplinkStatus {
        address: format!("{}/{}", lease.address, lease.prefix_len()),
        gateway: lease.router.map_or_else(String::new, |r| r.to_string()),
        nameservers: lease.dns.iter().map(ToString::to_string).collect(),
    }
}

fn share_error_kind(share_error: &ShareError) -> response::Kind {
    let code = match share_error {
        ShareError::Invalid(_) => ErrorCode::Invalid,
        ShareError::Conflict(_) => ErrorCode::Conflict,
        ShareError::Mount(_) => ErrorCode::Internal,
    };
    error(code, &share_error.to_string())
}

fn protocol_from_wire(protocol: i32) -> Result<Protocol, String> {
    match PortProtocol::try_from(protocol) {
        Ok(PortProtocol::Tcp) => Ok(Protocol::Tcp),
        Ok(PortProtocol::Udp) => Ok(Protocol::Udp),
        Ok(PortProtocol::Unspecified) | Err(_) => {
            Err(format!("unsupported port protocol {protocol}"))
        }
    }
}

fn port_from_wire(port: u32, what: &str) -> Result<u16, String> {
    u16::try_from(port).map_err(|_| format!("{what} {port} out of range"))
}

fn from_wire(mapping: v1::PortMapping) -> Result<ports::Request, String> {
    let protocol = protocol_from_wire(mapping.protocol)?;
    let target_address: IpAddr = mapping
        .target_address
        .parse()
        .map_err(|_| format!("invalid target address {:?}", mapping.target_address))?;
    let published_port = match port_from_wire(mapping.published_port, "published port")? {
        0 => None,
        port => Some(port),
    };
    Ok(ports::Request {
        protocol,
        published_port,
        target_address,
        target_port: port_from_wire(mapping.target_port, "target port")?,
        owner: mapping.owner,
    })
}

fn selector_from_wire(key: &v1::PortMappingKey) -> Result<Selector, String> {
    let family = match IpFamily::try_from(key.family) {
        Ok(IpFamily::Unspecified) => None,
        Ok(IpFamily::Ipv4) => Some(Family::Ipv4),
        Ok(IpFamily::Ipv6) => Some(Family::Ipv6),
        Err(_) => return Err(format!("unsupported address family {}", key.family)),
    };
    let port = port_from_wire(key.published_port, "published port")?;
    if port == 0 {
        return Err("published port 0".to_owned());
    }
    Ok(Selector {
        protocol: protocol_from_wire(key.protocol)?,
        family,
        port,
    })
}

fn to_wire(mapping: &ports::Mapping) -> v1::PortMapping {
    let protocol = match mapping.protocol {
        Protocol::Tcp => PortProtocol::Tcp,
        Protocol::Udp => PortProtocol::Udp,
    };
    v1::PortMapping {
        protocol: protocol.into(),
        published_port: u32::from(mapping.published_port),
        target_address: mapping.target_address.to_string(),
        target_port: u32::from(mapping.target_port),
        owner: mapping.owner.clone(),
    }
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
        DataDiskState, GetInfoRequest, ListPortMappingsRequest, PingRequest, PortMappingKey,
        Request, ServiceState, ShutdownAction, ShutdownRequest,
    };

    use super::*;
    use crate::shutdown::{DEFAULT_GRACE_PERIOD, PowerAction};

    /// Records the applied states; fails while `fail` is set.
    #[derive(Debug, Default)]
    struct FakeFirewall {
        applied: Vec<Vec<ports::Mapping>>,
        fail: bool,
    }

    impl Firewall for FakeFirewall {
        fn apply(&mut self, mappings: &[ports::Mapping]) -> Result<(), String> {
            if self.fail {
                return Err("rejected".to_owned());
            }
            self.applied.push(mappings.to_vec());
            Ok(())
        }
    }

    fn no_ports() -> PortForwarding<FakeFirewall> {
        PortForwarding::new(FakeFirewall::default())
    }

    /// Mounts nothing for real; fails for the tag `broken`.
    #[derive(Debug, Default)]
    struct FakeMounter;

    impl Mounter for FakeMounter {
        fn mount(&mut self, share: &crate::shares::Share) -> std::io::Result<()> {
            if share.tag == "broken" {
                return Err(std::io::Error::other("no such device"));
            }
            Ok(())
        }
    }

    fn no_shares() -> Shares<FakeMounter> {
        Shares::new(FakeMounter)
    }

    /// Handles `kind` as request 1 and returns the reply kind.
    fn call(ports: &mut PortForwarding<FakeFirewall>, kind: request::Kind) -> response::Kind {
        let handled = handle(
            request(1, Some(kind)),
            no_info,
            ports,
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(handled.shutdown, None);
        response_kind(&handled, 1).clone()
    }

    fn wire(protocol: PortProtocol, published: u32, target: &str, port: u32) -> v1::PortMapping {
        v1::PortMapping {
            protocol: protocol.into(),
            published_port: published,
            target_address: target.to_owned(),
            target_port: port,
            owner: "c1".to_owned(),
        }
    }

    fn add(mappings: Vec<v1::PortMapping>) -> request::Kind {
        request::Kind::AddPortMappings(AddPortMappingsRequest { mappings })
    }

    fn error_code(kind: &response::Kind) -> ErrorCode {
        let response::Kind::Error(error) = kind else {
            panic!("expected an error, got {kind:?}");
        };
        error.code()
    }

    fn request(id: u64, kind: Option<request::Kind>) -> HostMessage {
        HostMessage {
            message: Some(host_message::Message::Request(Request { id, kind })),
        }
    }

    fn info() -> GuestInfo {
        GuestInfo {
            kernel_release: "6.12.1-hafen".into(),
            uptime: Duration::from_millis(1234),
            containerd: ServiceStatus {
                state: ServiceState::Running.into(),
                pid: 77,
                restarts: 1,
                last_exit: "killed by SIGKILL".into(),
            },
            uplink: Some(Lease {
                address: std::net::Ipv4Addr::new(192, 168, 64, 5),
                netmask: std::net::Ipv4Addr::new(255, 255, 255, 0),
                router: Some(std::net::Ipv4Addr::new(192, 168, 64, 1)),
                dns: vec![std::net::Ipv4Addr::new(192, 168, 64, 1)],
                server: std::net::Ipv4Addr::new(192, 168, 64, 1),
                timing: None,
            }),
            data_disk: data_disk(),
        }
    }

    fn data_disk() -> DataDiskStatus {
        DataDiskStatus {
            state: DataDiskState::Mounted.into(),
            device: "/dev/vdb".into(),
            size_bytes: 64 << 30,
            used_bytes: 1 << 30,
            available_bytes: 60 << 30,
            error: String::new(),
            discard: true,
        }
    }

    /// Fails every system call: the tests of other requests must not touch it.
    #[derive(Debug, Default)]
    struct NoNet;

    impl NetSystem for NoNet {
        fn create_bridge(&mut self, _: &crate::bridge::Bridge) -> Result<(), String> {
            Ok(())
        }
        fn delete_bridge(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn apply_rules(&mut self, _: &[crate::bridge::Bridge]) -> Result<(), String> {
            Ok(())
        }
        fn create_namespace(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_namespace(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn add_endpoint(
            &mut self,
            _: &str,
            _: &str,
            _: &crate::bridge::Endpoint,
            _: &crate::bridge::Bridge,
        ) -> Result<(), String> {
            Err("no veth in tests".into())
        }
        fn remove_endpoint(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn set_default_route(
            &mut self,
            _: &str,
            _: Option<&crate::bridge::DefaultRoute>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn write_files(&mut self, _: &str, _: &crate::bridge::Files) -> Result<(), String> {
            Ok(())
        }
        fn remove_files(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn start_dns(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn stop_dns(&mut self, _: &str) {}
        fn update_dns(&mut self, _: crate::dns::Table) {}
    }

    fn no_net() -> Networking<NoNet> {
        Networking::new(NoNet)
    }

    fn no_rootfs(_: &rootfs::Plan) -> Result<Vec<RootfsFile>, ReadError> {
        panic!("the root file system must only be read for ReadRootfsFiles")
    }

    fn no_copy_up(_: &copyup::Plan) -> Result<bool, ReadError> {
        panic!("nothing must be copied but for CopyUp")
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
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(
            response_kind(&handled, 42),
            &response::Kind::Ping(PingResponse {})
        );
        assert_eq!(handled.shutdown, None);
    }

    #[test]
    fn get_info_reports_kernel_uptime_containerd_and_the_data_disk() {
        let handled = handle(
            request(1, Some(request::Kind::GetInfo(GetInfoRequest {}))),
            info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(
            response_kind(&handled, 1),
            &response::Kind::GetInfo(GetInfoResponse {
                init_version: INIT_VERSION.into(),
                kernel_release: "6.12.1-hafen".into(),
                uptime_ms: 1234,
                containerd: Some(ServiceStatus {
                    state: ServiceState::Running.into(),
                    pid: 77,
                    restarts: 1,
                    last_exit: "killed by SIGKILL".into(),
                }),
                data_disk: Some(data_disk()),
                uplink: Some(Box::new(UplinkStatus {
                    address: "192.168.64.5/24".into(),
                    gateway: "192.168.64.1".into(),
                    nameservers: vec!["192.168.64.1".into()],
                })),
            })
        );
    }

    #[test]
    fn shutdown_replies_first_and_returns_a_plan() {
        let shutdown = ShutdownRequest {
            action: ShutdownAction::Reboot.into(),
            grace_period_ms: 0,
        };
        let handled = handle(
            request(9, Some(request::Kind::Shutdown(shutdown))),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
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
        let handled = handle(
            request(5, None),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        let response::Kind::Error(error) = response_kind(&handled, 5) else {
            panic!("expected an error");
        };
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert_eq!(handled.shutdown, None);
    }

    fn read_request(paths: &[&str]) -> HostMessage {
        request(
            3,
            Some(request::Kind::ReadRootfsFiles(ReadRootfsFilesRequest {
                mounts: vec![v1::RootfsMount {
                    r#type: "bind".into(),
                    source: "/snapshots/1/fs".into(),
                    options: vec!["rbind".into()],
                }],
                paths: paths.iter().map(|&p| p.to_owned()).collect(),
            })),
        )
    }

    #[test]
    fn reads_rootfs_files_through_the_reader() {
        let handled = handle(
            read_request(&["/etc/passwd", "/etc/group"]),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            |plan| {
                assert_eq!(
                    plan.view,
                    rootfs::View::Directory("/snapshots/1/fs".to_owned())
                );
                Ok(plan
                    .paths
                    .iter()
                    .map(|path| RootfsFile {
                        found: path == "etc/passwd",
                        content: Vec::new(),
                    })
                    .collect())
            },
            no_copy_up,
        )
        .expect("reply");
        let response::Kind::ReadRootfsFiles(read) = response_kind(&handled, 3) else {
            panic!("expected files");
        };
        assert_eq!(
            read.files.iter().map(|f| f.found).collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[test]
    fn rootfs_errors_are_invalid_or_internal() {
        let invalid = handle(
            read_request(&["etc"]),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(error_code(response_kind(&invalid, 3)), ErrorCode::Invalid);
        let too_large = handle(
            read_request(&["/a"]),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            |_| Err(ReadError::TooLarge { path: "/a".into() }),
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(error_code(response_kind(&too_large, 3)), ErrorCode::Invalid);
        let failed = handle(
            read_request(&["/a"]),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            |_| Err(ReadError::System("mount failed: EPERM".into())),
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(error_code(response_kind(&failed, 3)), ErrorCode::Internal);
    }

    fn workdir_request(path: &str, options: &[&str]) -> MakeWorkdirRequest {
        MakeWorkdirRequest {
            mounts: vec![v1::RootfsMount {
                r#type: "overlay".into(),
                source: "overlay".into(),
                options: options.iter().map(|&option| option.to_owned()).collect(),
            }],
            path: path.to_owned(),
        }
    }

    const ACTIVE: &[&str] = &["upperdir=/s/9/fs", "workdir=/s/9/work", "lowerdir=/s/1/fs"];

    #[test]
    fn makes_the_workdir_through_the_maker() {
        for (outcome, state) in [
            (workdir::Outcome::Exists, WorkdirState::Exists),
            (workdir::Outcome::Created, WorkdirState::Created),
            (workdir::Outcome::NotADirectory, WorkdirState::NotADirectory),
        ] {
            let kind = make_workdir_kind(&workdir_request("/new/./sub/", ACTIVE), |plan| {
                assert_eq!(plan.components, ["new", "sub"]);
                Ok(outcome)
            });
            let response::Kind::MakeWorkdir(response) = kind else {
                panic!("expected MakeWorkdir, got {kind:?}");
            };
            assert_eq!(response.state(), state);
        }
    }

    #[test]
    fn workdir_errors_are_invalid_or_internal() {
        let never = |_: &workdir::Plan| -> Result<workdir::Outcome, ReadError> {
            panic!("an invalid request must not reach the maker")
        };
        let relative = make_workdir_kind(&workdir_request("srv", ACTIVE), never);
        assert_eq!(error_code(&relative), ErrorCode::Invalid);
        let read_only =
            make_workdir_kind(&workdir_request("/srv", &["ro", "lowerdir=/s/1/fs"]), never);
        assert_eq!(error_code(&read_only), ErrorCode::Invalid);
        let failed = make_workdir_kind(&workdir_request("/srv", ACTIVE), |_| {
            Err(ReadError::System("mount failed: EBUSY".into()))
        });
        assert_eq!(error_code(&failed), ErrorCode::Internal);
    }

    fn subpaths_request(subpath: &str) -> MountSubpathsRequest {
        MountSubpathsRequest {
            container_id: "c0".repeat(32),
            mounts: vec![v1::SubpathMount {
                index: 1,
                base: "/var/lib/v/1/fs".to_owned(),
                subpath: subpath.to_owned(),
            }],
        }
    }

    #[test]
    fn subpath_failures_are_answers_and_engine_errors_are_errors() {
        let mounted = mount_subpaths_kind(&subpaths_request("a/b"), |plan| {
            assert_eq!(plan.mounts[0].subpath, "a/b");
            Ok(())
        });
        assert_eq!(
            mounted,
            response::Kind::MountSubpaths(MountSubpathsResponse { failure: None })
        );
        let failure = v1::SubpathFailure {
            kind: v1::SubpathFailureKind::EscapesBase.into(),
            index: 1,
            message: "path concatenation escapes the base directory".to_owned(),
        };
        let escaped = mount_subpaths_kind(&subpaths_request("hack/root"), |_| {
            Err(subpath::Failure::Subpath(failure.clone()))
        });
        assert_eq!(
            escaped,
            response::Kind::MountSubpaths(MountSubpathsResponse {
                failure: Some(failure)
            })
        );
        let never = |_: &subpath::Plan| -> Result<(), subpath::Failure> {
            panic!("an invalid request must not reach the mounter")
        };
        let invalid = mount_subpaths_kind(&subpaths_request("../etc"), never);
        assert_eq!(error_code(&invalid), ErrorCode::Invalid);
        let failed = mount_subpaths_kind(&subpaths_request("a"), |_| {
            Err(subpath::Failure::System(
                "bind-mounting a subpath failed: EPERM".into(),
            ))
        });
        assert_eq!(error_code(&failed), ErrorCode::Internal);

        let request = |id: &str| UnmountSubpathsRequest {
            container_id: id.to_owned(),
            ..UnmountSubpathsRequest::default()
        };
        let id = "c0".repeat(32);
        let unmounted = unmount_subpaths_kind(&request(&id), |what| {
            assert_eq!(what, Unmount::Container(&id));
            Ok(())
        });
        assert_eq!(
            unmounted,
            response::Kind::UnmountSubpaths(UnmountSubpathsResponse {})
        );
        let all = UnmountSubpathsRequest {
            all: true,
            ..UnmountSubpathsRequest::default()
        };
        let swept = unmount_subpaths_kind(&all, |what| {
            assert_eq!(what, Unmount::All);
            Ok(())
        });
        assert_eq!(
            swept,
            response::Kind::UnmountSubpaths(UnmountSubpathsResponse {})
        );
        let both = UnmountSubpathsRequest {
            container_id: id.clone(),
            all: true,
        };
        assert_eq!(
            error_code(&unmount_subpaths_kind(&both, |_| panic!("never"))),
            ErrorCode::Invalid
        );
        let invalid = unmount_subpaths_kind(&request("../x"), |_| panic!("never"));
        assert_eq!(error_code(&invalid), ErrorCode::Invalid);
        let failed = unmount_subpaths_kind(&request(&id), |_| Err("EBUSY".to_owned()));
        assert_eq!(error_code(&failed), ErrorCode::Internal);
    }

    #[test]
    fn lists_processes_through_the_reader() {
        let kind = list_processes_kind(
            &ListProcessesRequest {
                pids: vec![7, 3, 7],
            },
            |pids| {
                assert_eq!(pids, [7, 3]);
                ListProcessesResponse {
                    uptime_ms: 1,
                    ..ListProcessesResponse::default()
                }
            },
        );
        let response::Kind::ListProcesses(response) = kind else {
            panic!("expected ListProcesses, got {kind:?}");
        };
        assert_eq!(response.uptime_ms, 1);
        let never = |_: &[u32]| -> ListProcessesResponse {
            panic!("an invalid request must not reach the reader")
        };
        let zero = list_processes_kind(&ListProcessesRequest { pids: vec![0] }, never);
        assert_eq!(error_code(&zero), ErrorCode::Invalid);
    }

    fn copy_request(path: &str) -> HostMessage {
        request(
            4,
            Some(request::Kind::CopyUp(CopyUpRequest {
                mounts: vec![v1::RootfsMount {
                    r#type: "bind".into(),
                    source: "/snapshots/1/fs".into(),
                    options: vec!["rbind".into()],
                }],
                path: path.to_owned(),
                target: "/snapshots/7/fs".to_owned(),
            })),
        )
    }

    #[test]
    fn copies_up_through_the_copier() {
        let handled = handle(
            copy_request("/var/lib/data"),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            |plan| {
                assert_eq!(plan.path, "var/lib/data");
                assert_eq!(plan.target, "/snapshots/7/fs");
                Ok(true)
            },
        )
        .expect("reply");
        assert_eq!(
            response_kind(&handled, 4),
            &response::Kind::CopyUp(CopyUpResponse { copied: true })
        );
        let invalid = handle(
            copy_request("data"),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            no_copy_up,
        )
        .expect("reply");
        assert_eq!(error_code(response_kind(&invalid, 4)), ErrorCode::Invalid);
        let failed = handle(
            copy_request("/data"),
            no_info,
            &mut no_ports(),
            &mut no_shares(),
            &mut no_net(),
            no_rootfs,
            |_| Err(ReadError::System("ENOSPC".into())),
        )
        .expect("reply");
        assert_eq!(error_code(response_kind(&failed, 4)), ErrorCode::Internal);
    }

    #[test]
    fn message_without_request_is_ignored() {
        assert_eq!(
            handle(
                HostMessage::default(),
                no_info,
                &mut no_ports(),
                &mut no_shares(),
                &mut no_net(),
                no_rootfs,
                no_copy_up
            ),
            None
        );
    }

    #[test]
    fn add_list_and_remove_port_mappings() {
        let mut ports = no_ports();
        let reply = call(
            &mut ports,
            add(vec![
                wire(PortProtocol::Tcp, 8080, "10.88.0.2", 80),
                wire(PortProtocol::Udp, 0, "fd00:88::2", 53),
            ]),
        );
        let expected = vec![
            wire(PortProtocol::Tcp, 8080, "10.88.0.2", 80),
            wire(PortProtocol::Udp, 32768, "fd00:88::2", 53),
        ];
        assert_eq!(
            reply,
            response::Kind::AddPortMappings(AddPortMappingsResponse {
                mappings: expected.clone(),
            })
        );
        assert_eq!(ports.firewall().applied.len(), 1);

        let reply = call(
            &mut ports,
            request::Kind::ListPortMappings(ListPortMappingsRequest {}),
        );
        assert_eq!(
            reply,
            response::Kind::ListPortMappings(ListPortMappingsResponse { mappings: expected })
        );

        let reply = call(
            &mut ports,
            request::Kind::RemovePortMappings(RemovePortMappingsRequest {
                keys: vec![PortMappingKey {
                    protocol: PortProtocol::Tcp.into(),
                    family: IpFamily::Ipv4.into(),
                    published_port: 8080,
                }],
                owner: String::new(),
            }),
        );
        assert_eq!(
            reply,
            response::Kind::RemovePortMappings(RemovePortMappingsResponse {
                removed: vec![wire(PortProtocol::Tcp, 8080, "10.88.0.2", 80)],
            })
        );
        assert_eq!(ports.list().len(), 1);
    }

    #[test]
    fn malformed_port_mappings_are_invalid() {
        let mut ports = no_ports();
        for mapping in [
            wire(PortProtocol::Unspecified, 80, "10.88.0.2", 80),
            wire(PortProtocol::Tcp, 70_000, "10.88.0.2", 80),
            wire(PortProtocol::Tcp, 80, "10.88.0.2", 70_000),
            wire(PortProtocol::Tcp, 80, "not-an-address", 80),
            wire(PortProtocol::Tcp, 80, "127.0.0.1", 80),
            v1::PortMapping {
                protocol: 9,
                ..wire(PortProtocol::Tcp, 80, "10.88.0.2", 80)
            },
        ] {
            let reply = call(&mut ports, add(vec![mapping.clone()]));
            assert_eq!(error_code(&reply), ErrorCode::Invalid, "{mapping:?}");
        }
        for key in [
            PortMappingKey {
                protocol: PortProtocol::Tcp.into(),
                family: 7,
                published_port: 80,
            },
            PortMappingKey {
                protocol: PortProtocol::Tcp.into(),
                family: IpFamily::Unspecified.into(),
                published_port: 0,
            },
            PortMappingKey {
                protocol: PortProtocol::Unspecified.into(),
                family: IpFamily::Unspecified.into(),
                published_port: 80,
            },
        ] {
            let reply = call(
                &mut ports,
                request::Kind::RemovePortMappings(RemovePortMappingsRequest {
                    keys: vec![key],
                    owner: String::new(),
                }),
            );
            assert_eq!(error_code(&reply), ErrorCode::Invalid, "{key:?}");
        }
        assert_eq!(ports.firewall().applied.len(), 0);
    }

    #[test]
    fn taken_port_is_a_conflict() {
        let mut ports = no_ports();
        call(
            &mut ports,
            add(vec![wire(PortProtocol::Tcp, 8080, "10.88.0.2", 80)]),
        );
        let reply = call(
            &mut ports,
            add(vec![wire(PortProtocol::Tcp, 8080, "10.88.0.3", 80)]),
        );
        assert_eq!(error_code(&reply), ErrorCode::Conflict);
    }

    #[test]
    fn firewall_failure_is_internal() {
        let mut ports = PortForwarding::new(FakeFirewall {
            fail: true,
            ..FakeFirewall::default()
        });
        let reply = call(
            &mut ports,
            add(vec![wire(PortProtocol::Tcp, 8080, "10.88.0.2", 80)]),
        );
        assert_eq!(error_code(&reply), ErrorCode::Internal);
        assert_eq!(ports.list().len(), 0);
    }

    #[test]
    fn remove_by_owner_removes_everything_of_that_owner() {
        let mut ports = no_ports();
        call(
            &mut ports,
            add(vec![
                wire(PortProtocol::Tcp, 80, "10.88.0.2", 80),
                wire(PortProtocol::Udp, 80, "10.88.0.2", 80),
            ]),
        );
        let response::Kind::RemovePortMappings(reply) = call(
            &mut ports,
            request::Kind::RemovePortMappings(RemovePortMappingsRequest {
                keys: Vec::new(),
                owner: "c1".to_owned(),
            }),
        ) else {
            panic!("expected a remove response");
        };
        assert_eq!(reply.removed.len(), 2);
        assert_eq!(ports.list().len(), 0);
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

    #[test]
    fn share_requests_mount_and_notify() {
        use hafen_guest_api::v1::{MountSharesRequest, NotifyFileChangesRequest, Share};

        let mut shares = no_shares();
        let mut send = |kind| {
            let handled = handle(
                request(3, Some(kind)),
                no_info,
                &mut no_ports(),
                &mut shares,
                &mut no_net(),
                no_rootfs,
                no_copy_up,
            )
            .expect("reply");
            response_kind(&handled, 3).clone()
        };
        let share = |tag: &str, mount_point: &str| Share {
            tag: tag.into(),
            mount_point: mount_point.into(),
            read_only: false,
            transport: 0,
            read_ahead_kb: 0,
            backing_tag: String::new(),
        };
        let mount = |shares| request::Kind::MountShares(MountSharesRequest { shares });

        assert_eq!(
            send(mount(vec![share("hafen-users", "/hafen-test-share")])),
            response::Kind::MountShares(MountSharesResponse {})
        );
        assert_eq!(
            error_code(&send(mount(vec![share("bad tag", "/x")]))),
            ErrorCode::Invalid
        );
        assert_eq!(
            error_code(&send(mount(vec![share("other", "/hafen-test-share")]))),
            ErrorCode::Conflict
        );
        assert_eq!(
            error_code(&send(mount(vec![share("broken", "/y")]))),
            ErrorCode::Internal
        );

        // The mount point does not exist on the test host: the path is skipped, not an error.
        assert_eq!(
            send(request::Kind::NotifyFileChanges(NotifyFileChangesRequest {
                paths: vec!["/hafen-test-share/a".into(), "/elsewhere".into()],
            })),
            response::Kind::NotifyFileChanges(NotifyFileChangesResponse {
                notified: 0,
                skipped: 2,
            })
        );
    }

    #[test]
    fn network_requests_change_the_networking_state() {
        let mut net = no_net();
        let mut send = |kind| {
            let handled = handle(
                request(4, Some(kind)),
                no_info,
                &mut no_ports(),
                &mut no_shares(),
                &mut net,
                no_rootfs,
                no_copy_up,
            )
            .expect("reply");
            response_kind(&handled, 4).clone()
        };
        let network = v1::BridgeNetwork {
            bridge: "br-a".into(),
            subnet: "172.18.0.0/16".into(),
            gateway: "172.18.0.1".into(),
            internal: false,
            masquerade: true,
            mtu: 0,
        };
        assert_eq!(
            send(request::Kind::ConfigureNetworks(
                v1::ConfigureNetworksRequest {
                    networks: vec![network.clone()],
                }
            )),
            response::Kind::ConfigureNetworks(v1::ConfigureNetworksResponse {})
        );
        let id = "ab".repeat(32);
        let sandbox = v1::Sandbox {
            id: id.clone(),
            hostname: "web\n".into(),
            ..v1::Sandbox::default()
        };
        assert_eq!(
            send(request::Kind::ConfigureSandbox(
                v1::ConfigureSandboxRequest {
                    sandbox: Some(sandbox.clone()),
                }
            )),
            response::Kind::ConfigureSandbox(v1::ConfigureSandboxResponse {
                network_namespace: format!("/run/hafen/netns/{id}"),
            })
        );
        assert_eq!(
            error_code(&send(request::Kind::ConfigureSandbox(
                v1::ConfigureSandboxRequest { sandbox: None }
            ))),
            ErrorCode::Invalid
        );
        // The system refuses the veth pair.
        let with_endpoint = v1::Sandbox {
            endpoints: vec![v1::Endpoint {
                bridge: "br-a".into(),
                interface: "eth0".into(),
                mac_address: "02:42:ac:12:00:02".into(),
                address: "172.18.0.2/16".into(),
                default_route: true,
                ..v1::Endpoint::default()
            }],
            ..sandbox
        };
        assert_eq!(
            error_code(&send(request::Kind::ConfigureSandbox(
                v1::ConfigureSandboxRequest {
                    sandbox: Some(with_endpoint),
                }
            ))),
            ErrorCode::Internal
        );
        assert_eq!(
            send(request::Kind::RemoveSandbox(v1::RemoveSandboxRequest {
                id
            })),
            response::Kind::RemoveSandbox(v1::RemoveSandboxResponse {})
        );
        assert_eq!(
            error_code(&send(request::Kind::RemoveSandbox(
                v1::RemoveSandboxRequest { id: "../x".into() }
            ))),
            ErrorCode::Invalid
        );
    }
}
