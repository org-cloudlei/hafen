//! `hafen-app --snapshots DIR` (feature `snapshots`): renders the app's own main window offscreen
//! with GPUI's `Window::render_to_image` and writes one PNG per scene, then quits.
//!
//! Only the app's window is rendered, never the screen: no screen recording permission is
//! involved. The first scenes show what the daemon link really reports for `--socket`; the others
//! use the local fixture below and are named `fixture-…`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use hafen_ui::gpui::{App, AsyncApp, WindowHandle, px, size};
use hafen_ui::theme::{Mode, Theme};

use crate::daemon::{Command, Container, DaemonLink, Engine, Link, LogEvent, Op, Snapshot, Vm};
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
        "fixture-logs-light",
        Source::Fixture,
        Page::Containers,
        Mode::Light,
    ),
    (
        "fixture-logs-dark",
        Source::Fixture,
        Page::Containers,
        Mode::Dark,
    ),
    (
        "fixture-narrow-containers-light",
        Source::Fixture,
        Page::Containers,
        Mode::Light,
    ),
    (
        "fixture-narrow-overview-dark",
        Source::Fixture,
        Page::Overview,
        Mode::Dark,
    ),
    (
        "fixture-wide-containers-dark",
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

/// Renders every scene into `dir` (then, with `act`, that container's lifecycle) and quits.
pub(crate) fn render(
    handle: WindowHandle<Workspace>,
    dir: PathBuf,
    act: Option<String>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        let mut result = render_all(handle, &dir, cx).await;
        if let (Ok(written), Some(name)) = (&mut result, act) {
            match act_on(handle, &dir, &name, cx).await {
                Ok(more) => written.extend(more),
                Err(error) => result = Err(error),
            }
        }
        let code = match result {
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
    let real_link = cx.update(|cx| Shared::get(cx).link.clone());
    let (isolated, mut commands) = DaemonLink::isolated(fixture(&socket));
    // Keep streams open while rendering both appearances. No fixture ID reaches the daemon.
    let _streams = cx.spawn(async move |_| {
        let mut streams = Vec::new();
        while let Some(command) = commands.recv().await {
            if let Command::Logs { events, .. } = command {
                for (stderr, data) in [
                    (false, "/docker-entrypoint.sh: Configuration complete; ready for start up\n"),
                    (true, "1#1: using the \"epoll\" event method\n1#1: start worker processes\n"),
                    (false, "172.17.0.1 - \"GET / HTTP/1.1\" 200 615\n172.17.0.1 - \"GET /favicon.ico HTTP/1.1\" 404 153\n"),
                ] {
                    events.send(LogEvent::Chunk { data: data.as_bytes().to_vec(), stderr }).ok();
                }
                streams.push(events);
            }
        }
    });
    let mut written = Vec::new();
    for (name, source, page, mode) in SCENES {
        let mut snapshot = match source {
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
        let narrow = name.contains("-narrow-");
        if narrow {
            snapshot.socket = "/tmp/hafen-development/workspaces/isolated-engine-for-integration-tests/containers/run/hafend.sock".into();
            if let Some(first) = snapshot
                .containers
                .as_mut()
                .and_then(|list| list.first_mut())
            {
                first.name = "checkout-service-production-europe-west-replica-008".into();
                first.image =
                    "registry.example.com/checkout/frontend/release:2026.12.15-arm64".into();
            }
        }
        cx.update(|cx| {
            let shared = cx.global_mut::<Shared>();
            shared.link = if matches!(source, Source::Live) {
                real_link.clone()
            } else {
                isolated.clone()
            };
            shared.snapshot = snapshot;
            // Engine scenes show the default app; only lab scenes show the lab pages.
            shared.lab = page.is_lab();
            cx.set_global(Theme::new(*mode));
            handle
                .update(cx, |workspace, window, cx| {
                    let (width, height) = if narrow {
                        (860., 540.)
                    } else if name.contains("-wide-") {
                        (1440., 900.)
                    } else {
                        (1180., 760.)
                    };
                    window.resize(size(px(width), px(height)));
                    if matches!(source, Source::Fixture) && *page == Page::Containers {
                        let selected = if narrow {
                            "checkout-service-production-europe-west-replica-008"
                        } else {
                            "web"
                        };
                        workspace.show_container(
                            selected,
                            usize::from(name.starts_with("fixture-logs-")),
                            window,
                            cx,
                        );
                    } else {
                        workspace.show(*page, window, cx);
                    }
                    window.refresh();
                })
                .map_err(|e| e.to_string())
        })?;
        written.push(capture(handle, dir, name, cx).await?);
    }
    cx.update(|cx| cx.global_mut::<Shared>().link = real_link);
    Ok(written)
}

/// Waits for the frame to settle and writes it to `dir/name.png`.
async fn capture(
    handle: WindowHandle<Workspace>,
    dir: &Path,
    name: &str,
    cx: &mut AsyncApp,
) -> Result<PathBuf, String> {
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
    Ok(path)
}

/// Copies the link's latest snapshot into the window (render mode does not follow it by itself).
fn follow_once(handle: WindowHandle<Workspace>, cx: &mut AsyncApp) {
    cx.update(|cx| {
        let snapshot = Shared::get(cx).link.current();
        let shared = cx.global_mut::<Shared>();
        shared.snapshot = snapshot;
        shared.lab = false;
        cx.set_global(Theme::new(Mode::Light));
        handle.update(cx, |_, window, _| window.refresh()).ok();
    });
}

/// Polls the link (render mode only) until `done` holds for container `id`, at most `limit`.
async fn wait_until(
    handle: WindowHandle<Workspace>,
    id: &str,
    limit: Duration,
    done: impl Fn(&Snapshot, Option<&Container>) -> bool,
    cx: &mut AsyncApp,
) -> Result<(), String> {
    let started = Instant::now();
    loop {
        follow_once(handle, cx);
        let snapshot = cx.update(|cx| Shared::get(cx).snapshot.clone());
        let container = snapshot
            .containers
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|c| c.id == id);
        if done(&snapshot, container) {
            return Ok(());
        }
        if started.elapsed() > limit {
            return Err(format!("timed out waiting for container {id}"));
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
}

/// Stops, starts and restarts container `name` through the link (the same commands the buttons
/// send) and renders the Overview and Logs tabs on the way.
async fn act_on(
    handle: WindowHandle<Workspace>,
    dir: &Path,
    name: &str,
    cx: &mut AsyncApp,
) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::new();
    follow_once(handle, cx);
    let show = |tab: usize, cx: &mut AsyncApp| -> Result<String, String> {
        cx.update(|cx| {
            handle
                .update(cx, |workspace, window, cx| {
                    workspace.show_container(name, tab, window, cx)
                })
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no container named {name}"))
        })
    };
    let id = show(0, cx)?;
    let busy = |s: &Snapshot, _: Option<&Container>| s.busy.contains_key(&id);
    let idle = |s: &Snapshot, _: Option<&Container>| !s.busy.contains_key(&id);
    // Sends `op` as the button does, and returns once the link reports it done.
    let run = async |op: Op, cx: &mut AsyncApp| -> Result<(), String> {
        let command = Command::Container { id: id.clone(), op };
        cx.update(|cx| Shared::send(command, cx));
        // A fast operation may finish between two looks: then the wait for `busy` times out.
        let _ = wait_until(handle, &id, Duration::from_secs(2), busy, cx).await;
        wait_until(handle, &id, Duration::from_secs(30), idle, cx).await
    };
    let running = |_: &Snapshot, c: Option<&Container>| c.is_some_and(Container::is_running);
    let pause = Duration::from_millis(1500);

    wait_until(handle, &id, Duration::from_secs(10), running, cx).await?;
    written.push(capture(handle, dir, "act-1-running-overview", cx).await?);
    show(1, cx)?;
    cx.background_executor().timer(pause).await;
    follow_once(handle, cx);
    written.push(capture(handle, dir, "act-2-running-logs", cx).await?);

    let stop = Command::Container {
        id: id.clone(),
        op: Op::Stop,
    };
    cx.update(|cx| Shared::send(stop, cx));
    wait_until(handle, &id, Duration::from_secs(5), busy, cx).await?;
    written.push(capture(handle, dir, "act-3-stopping", cx).await?);
    wait_until(handle, &id, Duration::from_secs(30), idle, cx).await?;
    cx.background_executor().timer(pause).await;
    follow_once(handle, cx);
    written.push(capture(handle, dir, "act-4-stopped-logs", cx).await?);
    show(0, cx)?;
    written.push(capture(handle, dir, "act-5-stopped-overview", cx).await?);

    show(1, cx)?;
    run(Op::Start, cx).await?;
    wait_until(handle, &id, Duration::from_secs(10), running, cx).await?;
    cx.background_executor().timer(pause).await;
    follow_once(handle, cx);
    written.push(capture(handle, dir, "act-6-started-logs", cx).await?);

    run(Op::Restart, cx).await?;
    wait_until(handle, &id, Duration::from_secs(10), running, cx).await?;
    cx.background_executor().timer(pause).await;
    follow_once(handle, cx);
    written.push(capture(handle, dir, "act-7-restarted-logs", cx).await?);
    if let Some((_, message)) = cx.update(|cx| Shared::get(cx).snapshot.action_error.clone()) {
        return Err(format!("an operation failed: {message}"));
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
