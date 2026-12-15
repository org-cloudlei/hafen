//! Hafen desktop app built on GPUI (PLAN.md 8; Phase 0 spike #23).
//!
//! The app is an ordinary client of `hafend` through `hafen-client` (ADR-003, no FFI): closing
//! or crashing it never affects containers. It reaches GPUI only through `hafen-ui`.
//!
//! ```text
//! hafen-app [--socket PATH]          the app (socket default: $HAFEN_SOCKET or ~/.hafen/run/hafend.sock)
//! hafen-app --bench-scroll           scroll the 100,000-line fixture, print frame statistics, quit
//! hafen-app --startup-probe          print the time to the first frame as JSON, quit
//! hafen-app --snapshots DIR          render the window offscreen to PNGs, quit (feature `snapshots`)
//! ```

// The engine logic below is platform-neutral and tested everywhere; the window only exists on macOS.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod bench;
mod daemon;
mod fixtures;
mod present;

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod shared;
#[cfg(all(target_os = "macos", feature = "snapshots"))]
mod snapshots;
#[cfg(target_os = "macos")]
mod workspace;

use std::path::PathBuf;
use std::process::ExitCode;

/// How the app runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The normal app.
    App,
    /// Scroll benchmark of the log view; prints JSON lines and quits.
    BenchScroll { seconds: u64 },
    /// Prints the time to the first frame and quits.
    StartupProbe,
    /// Renders the window offscreen into PNG files in the directory and quits.
    Snapshots { dir: PathBuf },
}

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub socket: Option<PathBuf>,
}

const USAGE: &str =
    "usage: hafen-app [--socket PATH] [--bench-scroll [--seconds N] | --startup-probe]";

/// Parses the arguments (without the program name).
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        mode: Mode::App,
        socket: None,
    };
    let mut seconds = 8;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                options.socket = Some(args.next().ok_or("--socket needs a path")?.into());
            }
            "--bench-scroll" => options.mode = Mode::BenchScroll { seconds: 0 },
            "--seconds" => {
                seconds = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|s| *s > 0)
                    .ok_or("--seconds needs a positive number")?;
            }
            "--startup-probe" => options.mode = Mode::StartupProbe,
            "--snapshots" if cfg!(feature = "snapshots") => {
                options.mode = Mode::Snapshots {
                    dir: args.next().ok_or("--snapshots needs a directory")?.into(),
                };
            }
            "-h" | "--help" => return Err(USAGE.to_owned()),
            // macOS passes -psn_… when launched from Finder; ignore it.
            other if other.starts_with("-psn_") => {}
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if let Mode::BenchScroll { seconds: s } = &mut options.mode {
        *s = seconds;
    }
    Ok(options)
}

fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HAFEN_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    run(options)
}

#[cfg(target_os = "macos")]
fn run(options: Options) -> ExitCode {
    app::run(options)
}

#[cfg(not(target_os = "macos"))]
fn run(_: Options) -> ExitCode {
    eprintln!("hafen-app: v1.0 supports macOS only (ADR-001)");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&[]).map(|o| o.mode), Ok(Mode::App));
        assert_eq!(
            parse(&["--bench-scroll"]).map(|o| o.mode),
            Ok(Mode::BenchScroll { seconds: 8 })
        );
        assert_eq!(
            parse(&["--seconds", "3", "--bench-scroll"]).map(|o| o.mode),
            Ok(Mode::BenchScroll { seconds: 3 })
        );
        assert_eq!(
            parse(&["--socket", "/tmp/h.sock"]).map(|o| o.socket),
            Ok(Some(PathBuf::from("/tmp/h.sock")))
        );
        assert_eq!(
            parse(&["--startup-probe"]).map(|o| o.mode),
            Ok(Mode::StartupProbe)
        );
        assert!(parse(&["--seconds", "0"]).is_err());
        assert!(parse(&["--nope"]).is_err());
        assert_eq!(parse(&["-psn_0_12345"]).map(|o| o.mode), Ok(Mode::App));
    }
}
