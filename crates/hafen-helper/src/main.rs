//! `hafen-helper`: the privileged helper, kept as small as possible.
//!
//! launchd starts `hafen-helper serve` as root on the first connection to its Mach service (the
//! app registers it with `SMAppService`). The other commands are for development and on-device
//! validation; only `service register`/`unregister` and `call sync`/`clear` change anything.
//! See `README.md`.

use std::process::ExitCode;

#[cfg(target_os = "macos")]
const USAGE: &str = "\
usage: hafen-helper <command>

  serve                           run the XPC service (launchd starts it as root)
  service status|register|unregister
                                  SMAppService state of the daemon (from inside the app bundle)
  routes                          print the host's IPv4 routes as the helper sees them
  check <gateway> <prefix>...     dry run: which routes a sync would add, and why others not
  call status|clear               ask the installed helper (as hafend does)
  call sync <gateway> <prefix>... ask the installed helper to set routes (changes the host!)
  version                         print the version and the protocol version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hafen-helper: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn run(args: &[&str]) -> Result<(), String> {
    match args {
        ["version"] => {
            println!(
                "hafen-helper {} (protocol {})",
                env!("CARGO_PKG_VERSION"),
                hafen_net::protocol::VERSION
            );
            Ok(())
        }
        _ => Err("the route helper only runs on macOS".to_owned()),
    }
}

#[cfg(target_os = "macos")]
fn run(args: &[&str]) -> Result<(), String> {
    macos::run(args)
}

#[cfg(target_os = "macos")]
mod macos {
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    use hafen_helper::server::{RouteTable, Server};
    use hafen_helper::system::SystemRoutes;
    use hafen_helper::xpc::{Client, Events, Listener};
    use hafen_helper::{CLIENT_REQUIREMENT, HELPER_REQUIREMENT, SERVICE_NAME, service};
    use hafen_net::Ipv4Prefix;
    use hafen_net::policy::{self, Owned};
    use hafen_net::protocol::{Reply, Request, VERSION};

    use super::USAGE;

    pub(super) fn run(args: &[&str]) -> Result<(), String> {
        match args {
            ["serve"] => serve(),
            ["service", "status"] => {
                println!("{}", service::status());
                Ok(())
            }
            ["service", "register"] => service::register(),
            ["service", "unregister"] => service::unregister(),
            ["routes"] => routes(),
            ["check", gateway, prefixes @ ..] => check(gateway, prefixes),
            ["call", "status"] => call(&Request::Status),
            ["call", "clear"] => call(&Request::Clear),
            ["call", "sync", gateway, prefixes @ ..] => call(&Request::Sync {
                gateway: address(gateway)?,
                destinations: parse(prefixes)?,
            }),
            ["version"] => {
                println!(
                    "hafen-helper {} (protocol {VERSION}, client requirement {})",
                    env!("CARGO_PKG_VERSION"),
                    CLIENT_REQUIREMENT.unwrap_or("not set: `serve` refuses to run")
                );
                Ok(())
            }
            _ => Err(USAGE.to_owned()),
        }
    }

    fn address(text: &str) -> Result<Ipv4Addr, String> {
        text.parse()
            .map_err(|_| format!("`{text}` is not an IPv4 address"))
    }

    fn parse(prefixes: &[&str]) -> Result<Vec<Ipv4Prefix>, String> {
        prefixes
            .iter()
            .map(|p| {
                p.parse()
                    .map_err(|e: hafen_net::prefix::PrefixError| e.to_string())
            })
            .collect()
    }

    /// Exits when the last client is gone; launchd starts the helper again on demand.
    struct ExitWhenIdle;

    impl Events for ExitWhenIdle {
        fn idle(&self) {
            tracing::info!("no clients left; exiting");
            std::process::exit(0);
        }
    }

    fn serve() -> Result<(), String> {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_env("HAFEN_LOG")
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        let requirement = CLIENT_REQUIREMENT.ok_or(
            "built without HAFEN_HELPER_CLIENT_REQUIREMENT: refusing to serve unauthenticated \
             clients (see crates/hafen-helper/README.md)",
        )?;
        if !hafen_helper::system::is_root() {
            return Err("`serve` must run as root (launchd starts it)".to_owned());
        }
        let server = Arc::new(Server::new(SystemRoutes::default()));
        match server.recover() {
            Ok(removed) => {
                for (destination, gateway) in removed {
                    tracing::info!(%destination, %gateway, "removed a stale route");
                }
            }
            Err(error) => tracing::warn!(%error, "cannot read the routing table"),
        }
        let _listener =
            Listener::mach_service(SERVICE_NAME, requirement, server, Arc::new(ExitWhenIdle))
                .map_err(|e| e.to_string())?;
        tracing::info!(service = SERVICE_NAME, "serving");
        // XPC delivers events on its own queues; this thread only keeps the process alive.
        loop {
            std::thread::park();
        }
    }

    fn routes() -> Result<(), String> {
        let host = SystemRoutes::default()
            .snapshot()
            .map_err(|e| e.to_string())?;
        for interface in &host.interfaces {
            println!(
                "interface {} {}/{}",
                interface.name, interface.address, interface.prefix
            );
        }
        for route in &host.routes {
            let gateway = route.gateway.map_or("link".to_owned(), |g| g.to_string());
            let mut notes = Vec::new();
            if route.marked {
                notes.push("hafen");
            }
            if route.cloned {
                notes.push("cloned");
            }
            println!(
                "route {} via {gateway} on {} {}",
                route.destination,
                route.interface.as_deref().unwrap_or("?"),
                notes.join(",")
            );
        }
        Ok(())
    }

    fn check(gateway: &str, prefixes: &[&str]) -> Result<(), String> {
        let gateway = address(gateway)?;
        let desired = parse(prefixes)?;
        let host = SystemRoutes::default()
            .snapshot()
            .map_err(|e| e.to_string())?;
        let bridge = policy::check_gateway(&host, gateway).map_err(|e| e.to_string())?;
        println!(
            "gateway {gateway} on {} ({})",
            bridge.name,
            bridge.network()
        );
        let plan = policy::plan(
            &host,
            &Owned::default(),
            &std::collections::BTreeSet::default(),
            gateway,
            &desired,
        );
        for destination in plan.add {
            println!("would add {destination} via {gateway}");
        }
        for (destination, why) in plan.rejected {
            println!("would refuse {destination}: {why}");
        }
        Ok(())
    }

    fn call(request: &Request) -> Result<(), String> {
        let client =
            Client::mach_service(SERVICE_NAME, HELPER_REQUIREMENT).map_err(|e| e.to_string())?;
        let Reply {
            gateway,
            active,
            rejected,
        } = client.call(request).map_err(|e| e.to_string())?;
        if let Some(gateway) = gateway {
            println!("gateway {gateway}");
        }
        for destination in active {
            println!("active {destination}");
        }
        for (destination, why) in rejected {
            println!("refused {destination}: {why}");
        }
        // `call sync` keeps its routes only while connected: the helper removes them when this
        // process exits. Useful to see the routes appear and disappear.
        if matches!(request, Request::Sync { .. }) {
            println!("routes stay until this command exits; press Enter to remove them");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }
        Ok(())
    }
}
