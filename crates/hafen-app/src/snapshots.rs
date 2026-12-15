//! `hafen-app --snapshots DIR` (feature `snapshots`): renders the app's own main window offscreen
//! with GPUI's `Window::render_to_image` and writes one PNG per scene, then quits.
//!
//! Only the app's window is rendered, never the screen: no screen recording permission is
//! involved. The first scenes show what the daemon link really reports for `--socket`; the others
//! use the local fixture below and are named `fixture-…`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use hafen_ui::gpui::{App, AsyncApp, WindowHandle};
use hafen_ui::theme::{Mode, Theme};

use crate::daemon::{Container, Engine, Link, Snapshot, Vm};
use crate::shared::Shared;
use crate::workspace::{Page, Workspace};

/// Where a scene's state comes from.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// What the link reports for the app's socket.
    Live,
    /// The fixture in [`fixture`].
    Fixture,
    /// The fixture's engine with a running VM but no containers.
    FixtureEmpty,
    /// The link's socket, but never reached.
    Disconnected,
}

const SCENES: &[(&str, Source, Page, Mode)] = &[
    (
        "live-overview-light",
        Source::Live,
        Page::Overview,
        Mode::Light,
    ),
    (
        "live-containers-light",
        Source::Live,
        Page::Containers,
        Mode::Light,
    ),
    (
        "disconnected-overview-light",
        Source::Disconnected,
        Page::Overview,
        Mode::Light,
    ),
    (
        "disconnected-overview-dark",
        Source::Disconnected,
        Page::Overview,
        Mode::Dark,
    ),
    (
        "disconnected-containers-light",
        Source::Disconnected,
        Page::Containers,
        Mode::Light,
    ),
    (
        "fixture-empty-containers-light",
        Source::FixtureEmpty,
        Page::Containers,
        Mode::Light,
    ),
    (
        "fixture-empty-containers-dark",
        Source::FixtureEmpty,
        Page::Containers,
        Mode::Dark,
    ),
    (
        "fixture-overview-light",
        Source::Fixture,
        Page::Overview,
        Mode::Light,
    ),
    (
        "fixture-overview-dark",
        Source::Fixture,
        Page::Overview,
        Mode::Dark,
    ),
    (
        "fixture-containers-light",
        Source::Fixture,
        Page::Containers,
        Mode::Light,
    ),
    (
        "fixture-containers-dark",
        Source::Fixture,
        Page::Containers,
        Mode::Dark,
    ),
    (
        "lab-log-stress-light",
        Source::Fixture,
        Page::LogStress,
        Mode::Light,
    ),
    (
        "lab-log-stress-dark",
        Source::Fixture,
        Page::LogStress,
        Mode::Dark,
    ),
    (
        "lab-text-input-light",
        Source::Fixture,
        Page::TextInput,
        Mode::Light,
    ),
    (
        "lab-controls-light",
        Source::Fixture,
        Page::Controls,
        Mode::Light,
    ),
    (
        "lab-controls-dark",
        Source::Fixture,
        Page::Controls,
        Mode::Dark,
    ),
];

/// A local, clearly invented engine state: three containers that exist nowhere.
fn fixture(socket: &Path) -> Snapshot {
    let container =
        |id: &str, name: &str, image: &str, state: &str, status: &str, ports: &[&str]| Container {
            id: format!("{id}{}", "0".repeat(64 - id.len())),
            name: name.to_owned(),
            image: image.to_owned(),
            state: state.to_owned(),
            status: status.to_owned(),
            ports: ports.iter().map(|p| (*p).to_owned()).collect(),
        };
    let mut snapshot = Snapshot::new(socket.to_owned());
    snapshot.link = Link::Connected;
    snapshot.engine = Some(Engine {
        version: "0.0.0 (fixture)".to_owned(),
        vm: Vm::Running,
        vm_error: String::new(),
        containerd_version: "v2.1.4".to_owned(),
        containerd_error: String::new(),
        data_disk: "Mounted, 1.4 GB of 64.0 GB used".to_owned(),
    });
    snapshot.containers = Some(vec![
        container(
            "f1a2b3c4d5e6",
            "web",
            "nginx:alpine",
            "running",
            "Up 12 minutes",
            &["127.0.0.1:8080->80/tcp"],
        ),
        container(
            "a9b8c7d6e5f4",
            "worker",
            "fixture/worker:dev",
            "running",
            "Up 12 minutes",
            &[],
        ),
        container(
            "0c1d2e3f4a5b",
            "migrate",
            "postgres:17",
            "exited",
            "Exited (0) 11 minutes ago",
            &[],
        ),
    ]);
    snapshot.last_event = Some("container start web".to_owned());
    snapshot.updated = Some(SystemTime::now());
    snapshot
}

fn disconnected(socket: &Path) -> Snapshot {
    let mut snapshot = Snapshot::new(socket.to_owned());
    snapshot.link = Link::Disconnected {
        reason: "hafend is not running (no socket)".to_owned(),
        retry_in: Duration::from_secs(4),
    };
    snapshot
}

/// Renders every scene into `dir` and quits.
pub(crate) fn render(handle: WindowHandle<Workspace>, dir: PathBuf, cx: &mut App) {
    cx.spawn(async move |cx| {
        let code = match render_all(handle, &dir, cx).await {
            Ok(written) => {
                for path in written {
                    println!("{}", path.display());
                }
                0
            }
            Err(error) => {
                eprintln!("hafen-app: snapshots failed: {error}");
                1
            }
        };
        cx.update(|cx| cx.quit());
        if code != 0 {
            std::process::exit(code);
        }
    })
    .detach();
}

async fn render_all(
    handle: WindowHandle<Workspace>,
    dir: &Path,
    cx: &mut AsyncApp,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let live = wait_for_link(cx).await;
    let socket = live.socket.clone();
    let mut written = Vec::new();
    for (name, source, page, mode) in SCENES {
        let snapshot = match source {
            Source::Live => live.clone(),
            Source::Fixture => fixture(&socket),
            Source::FixtureEmpty => {
                let mut snapshot = fixture(&socket);
                snapshot.containers = Some(Vec::new());
                snapshot.last_event = None;
                snapshot.docker_socket = Some(socket.with_file_name("docker.sock"));
                snapshot
            }
            Source::Disconnected => disconnected(&socket),
        };
        cx.update(|cx| {
            let shared = cx.global_mut::<Shared>();
            shared.snapshot = snapshot;
            // Engine scenes show the default app; only lab scenes show the lab pages.
            shared.lab = page.is_lab();
            cx.set_global(Theme::new(*mode));
            handle
                .update(cx, |workspace, window, cx| {
                    workspace.show(*page, window, cx);
                    window.refresh();
                })
                .map_err(|e| e.to_string())
        })?;
        // Two display frames at least, plus time for the first glyph rasterization.
        cx.background_executor()
            .timer(Duration::from_millis(350))
            .await;
        let image = cx.update(|cx| {
            handle
                .update(cx, |_, window, _| window.render_to_image())
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        })?;
        let path = dir.join(format!("{name}.png"));
        image
            .save(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

/// The link's snapshot once it has left `Connecting` (at most a few seconds).
async fn wait_for_link(cx: &mut AsyncApp) -> Snapshot {
    let started = Instant::now();
    loop {
        let snapshot = cx.update(|cx| Shared::get(cx).link.current());
        let settled = !matches!(snapshot.link, Link::Connecting) && snapshot.updated.is_some()
            || matches!(snapshot.link, Link::Disconnected { .. });
        if settled || started.elapsed() > Duration::from_secs(5) {
            return snapshot;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
}
