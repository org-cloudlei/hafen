//! App lifecycle on macOS: the native menu bar, the main window, the menu bar status item and the
//! benchmark modes.

use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hafen_ui::actions::text;
use hafen_ui::gpui::{
    App, AppContext as _, Bounds, Entity, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType,
    TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions, actions, point, px, size,
};
use hafen_ui::log_view::LogView;
use hafen_ui::status_item::StatusItem;
use hafen_ui::theme::Theme;

use crate::bench::{Jumps, frame_stats, sweep_offset};
use crate::daemon::{Command, DaemonLink};
use crate::present;
use crate::shared::Shared;
use crate::workspace::{
    FocusFilter, Page, Refresh, ShowContainers, ShowControls, ShowLogStress, ShowOverview,
    ShowTerminal, ShowTextInput, Workspace,
};
use crate::{Mode, Options};

actions!(
    hafen_app,
    [
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        CloseWindow,
        Minimize,
        Zoom,
        OpenMainWindow
    ]
);

/// The main window, if open.
#[derive(Default)]
struct MainWindow(Option<WindowHandle<Workspace>>);

impl hafen_ui::gpui::Global for MainWindow {}

/// The status item lives as long as the app.
struct StatusItemHolder(Option<StatusItem>);

impl hafen_ui::gpui::Global for StatusItemHolder {}

pub(crate) fn bind_app_keys(lab: bool, cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("cmd-0", OpenMainWindow, None),
        KeyBinding::new("cmd-1", ShowOverview, Some("Workspace")),
        KeyBinding::new("cmd-2", ShowContainers, Some("Workspace")),
        KeyBinding::new("cmd-r", Refresh, Some("Workspace")),
    ]);
    if lab {
        cx.bind_keys([
            KeyBinding::new("cmd-3", ShowLogStress, Some("Workspace")),
            KeyBinding::new("cmd-4", ShowTerminal, Some("Workspace")),
            KeyBinding::new("cmd-5", ShowTextInput, Some("Workspace")),
            KeyBinding::new("cmd-6", ShowControls, Some("Workspace")),
            KeyBinding::new("cmd-f", FocusFilter, Some("Workspace")),
        ]);
    }
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenMainWindow, cx| open_main_window(cx, |_, _| {}));
    cx.on_action(|_: &CloseWindow, cx| {
        if let Some(window) = cx.active_window() {
            window
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        }
    });
    cx.on_action(|_: &Minimize, cx| {
        if let Some(window) = cx.active_window() {
            window
                .update(cx, |_, window, _| window.minimize_window())
                .ok();
        }
    });
    cx.on_action(|_: &Zoom, cx| {
        if let Some(window) = cx.active_window() {
            window.update(cx, |_, window, _| window.zoom_window()).ok();
        }
    });
}

/// The native menu bar (macOS conventions: app, Edit, View, Window).
fn set_menus(lab: bool, cx: &mut App) {
    let mut view = vec![
        MenuItem::action("Overview", ShowOverview),
        MenuItem::action("Containers", ShowContainers),
        MenuItem::separator(),
    ];
    if lab {
        view.extend([
            MenuItem::action("Log Stress Test", ShowLogStress),
            MenuItem::action("Terminal", ShowTerminal),
            MenuItem::action("Text & IME", ShowTextInput),
            MenuItem::action("Controls", ShowControls),
            MenuItem::separator(),
            MenuItem::action("Filter Log", FocusFilter),
        ]);
    }
    view.push(MenuItem::action("Refresh", Refresh));
    cx.set_menus([
        Menu::new("Hafen").items([
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Hafen", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Hafen", Quit),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Cut", text::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", text::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", text::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", text::SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Emoji & Symbols", text::ShowCharacterPalette),
        ]),
        Menu::new("View").items(view),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
            MenuItem::separator(),
            MenuItem::action("Hafen", OpenMainWindow),
            MenuItem::action("Close Window", CloseWindow),
        ]),
    ]);
}

fn window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Hafen".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(18.), px(19.))),
        }),
        window_min_size: Some(size(px(860.), px(540.))),
        app_id: Some("dev.hafen.app".into()),
        ..WindowOptions::default()
    }
}

/// Opens the main window, or brings the existing one to the front, then calls `then` with it.
fn open_main_window(cx: &mut App, then: impl FnOnce(WindowHandle<Workspace>, &mut App) + 'static) {
    if let Some(handle) = cx.try_global::<MainWindow>().and_then(|w| w.0)
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        cx.activate(true);
        then(handle, cx);
        return;
    }
    let opening = cx.open_window(window_options(cx), |window, cx| {
        Theme::install(window.appearance(), cx);
        cx.new(|cx| Workspace::new(window, cx))
    });
    cx.spawn(async move |cx| match opening.await {
        Ok(handle) => cx.update(|cx| {
            cx.set_global(MainWindow(Some(handle)));
            cx.activate(true);
            then(handle, cx);
        }),
        Err(error) => {
            tracing::error!(%error, "could not open the main window");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}

/// Mirrors the link's snapshots into the `Shared` global and the status item.
fn follow_snapshots(cx: &mut App) {
    let mut rx = Shared::get(cx).link.subscribe();
    cx.spawn(async move |cx| {
        while rx.changed().await.is_ok() {
            let snapshot = rx.borrow_and_update().clone();
            cx.update(|cx| {
                cx.global_mut::<Shared>().snapshot = snapshot;
                update_status_item(cx);
            });
        }
    })
    .detach();
}

fn update_status_item(cx: &mut App) {
    let (tooltip, glyph, entries) = present::status_menu(&Shared::get(cx).snapshot);
    if !cx.has_global::<StatusItemHolder>() {
        return;
    }
    if let Some(item) = cx.global_mut::<StatusItemHolder>().0.as_mut()
        && let Err(error) = item.update(&tooltip, glyph, entries)
    {
        tracing::warn!(%error, "could not update the status item");
    }
}

fn install_status_item(cx: &mut App) {
    let (tooltip, glyph, entries) = present::status_menu(&Shared::get(cx).snapshot);
    match StatusItem::new(&tooltip, glyph, entries) {
        Ok((item, clicks)) => {
            cx.set_global(StatusItemHolder(Some(item)));
            cx.spawn(async move |cx| {
                while let Ok(id) = clicks.recv().await {
                    cx.update(|cx| status_menu_clicked(&id, cx));
                }
            })
            .detach();
        }
        Err(error) => tracing::warn!(%error, "no menu bar item"),
    }
}

#[cfg(test)]
pub(crate) fn simulate_status_click(handle: WindowHandle<Workspace>, id: &str, cx: &mut App) {
    cx.set_global(MainWindow(Some(handle)));
    status_menu_clicked(id, cx);
}

fn status_menu_clicked(id: &str, cx: &mut App) {
    match id {
        "open" => open_main_window(cx, |_, _| {}),
        "refresh" => Shared::send(Command::Refresh, cx),
        "reconnect" => Shared::send(Command::Reconnect, cx),
        "quit" => cx.quit(),
        other => {
            if let Some(id) = other.strip_prefix("container:") {
                let id = id.to_owned();
                open_main_window(cx, move |handle, cx| {
                    handle
                        .update(cx, |workspace, window, cx| {
                            workspace.reveal_container(&id, window, cx);
                        })
                        .ok();
                });
            }
        }
    }
}

fn unix_ms(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Runs the app until it quits.
pub(crate) fn run(options: Options) -> ExitCode {
    let started = Instant::now();
    let started_unix = SystemTime::now();
    let socket = options
        .socket
        .clone()
        .or_else(hafen_core::paths::socket_path)
        .unwrap_or_else(|| "hafend.sock".into());
    let lab = options.lab_enabled();
    let link = match DaemonLink::spawn(socket, options.docker_socket()) {
        Ok(link) => link,
        Err(error) => {
            eprintln!("hafen-app: could not start the daemon link: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mode = options.mode;
    let app = hafen_ui::application();
    app.on_reopen(|cx| open_main_window(cx, |_, _| {}));
    app.run(move |cx| {
        Theme::install(cx.window_appearance(), cx);
        hafen_ui::actions::bind_keys(cx);
        bind_app_keys(lab, cx);
        set_menus(lab, cx);
        let snapshot = link.current();
        cx.set_global(Shared {
            link,
            snapshot,
            lab,
        });
        // Snapshot renders set their own state; everything else follows the daemon.
        if !matches!(mode, Mode::Snapshots { .. }) {
            follow_snapshots(cx);
        }
        open_main_window(cx, move |handle, cx| match mode {
            Mode::App => install_status_item(cx),
            Mode::StartupProbe => startup_probe(handle, started, started_unix, cx),
            Mode::BenchScroll { seconds } => bench_scroll(handle, seconds, cx),
            #[cfg(feature = "snapshots")]
            Mode::Snapshots { dir, act } => crate::snapshots::render(handle, dir, act, cx),
            #[cfg(not(feature = "snapshots"))]
            Mode::Snapshots { .. } => cx.quit(),
        });
    });
    ExitCode::SUCCESS
}

/// Prints when the first frame was rendered and quits.
fn startup_probe(
    handle: WindowHandle<Workspace>,
    started: Instant,
    started_unix: SystemTime,
    cx: &mut App,
) {
    handle
        .update(cx, |_, window, _| {
            window.on_next_frame(move |_, cx| {
                let main_to_frame = started.elapsed();
                println!(
                    "{{\"main_unix_ms\":{},\"first_frame_unix_ms\":{},\"main_to_first_frame_ms\":{:.1}}}",
                    unix_ms(started_unix),
                    unix_ms(SystemTime::now()),
                    main_to_frame.as_secs_f64() * 1000.0
                );
                cx.quit();
            });
        })
        .ok();
}

/// State of the scroll benchmark across frames.
struct ScrollBench {
    log: Entity<LogView>,
    phase: usize,
    phase_start: Instant,
    last: Instant,
    intervals: Vec<Duration>,
    jumps: Jumps,
    seconds: u64,
}

const PHASES: [&str; 2] = ["smooth", "jump"];
/// Sweep speed of the "smooth" phase: a fast flick, about 170 rows per second.
const SWEEP_PX_PER_S: f64 = 3000.0;

/// Scrolls the 100,000-line fixture frame by frame and prints frame statistics per phase:
/// `smooth` sweeps at 3000 px/s, `jump` shows a random part of the log every frame.
fn bench_scroll(handle: WindowHandle<Workspace>, seconds: u64, cx: &mut App) {
    let log = handle
        .update(cx, |workspace, window, cx| {
            workspace.show(Page::LogStress, window, cx);
            workspace.ensure_log(cx)
        })
        .ok();
    let Some(log) = log else {
        cx.quit();
        return;
    };
    // Let layout settle (fonts, first frame) before measuring.
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(800))
            .await;
        cx.update(|cx| {
            let now = Instant::now();
            let state = Rc::new(RefCell::new(ScrollBench {
                log,
                phase: 0,
                phase_start: now,
                last: now,
                intervals: Vec::new(),
                jumps: Jumps::default(),
                seconds,
            }));
            handle
                .update(cx, |_, window, cx| bench_frame(&state, window, cx))
                .ok();
        });
    })
    .detach();
}

fn bench_frame(state: &Rc<RefCell<ScrollBench>>, window: &mut Window, cx: &mut App) {
    let now = Instant::now();
    let mut s = state.borrow_mut();
    // The first callback of a phase only starts its clock.
    if s.last != s.phase_start {
        let interval = now - s.last;
        s.intervals.push(interval);
    }
    s.last = now;
    let elapsed = now - s.phase_start;
    if elapsed >= Duration::from_secs(s.seconds) {
        let summary = frame_stats(&s.intervals);
        let refresh = window
            .refresh_interval(cx)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let lines = s.log.read(cx).model().total();
        let viewport = window.viewport_size();
        println!(
            "{}",
            summary.to_json(
                PHASES[s.phase],
                &[
                    ("lines", lines.to_string()),
                    ("display_refresh_ms", format!("{refresh:.2}")),
                    (
                        "viewport",
                        format!(
                            "\"{}x{}\"",
                            f32::from(viewport.width),
                            f32::from(viewport.height)
                        )
                    ),
                    ("scale", format!("{:.1}", window.scale_factor())),
                ],
            )
        );
        s.phase += 1;
        s.intervals.clear();
        s.phase_start = now;
        s.last = now;
        if s.phase >= PHASES.len() {
            cx.quit();
            return;
        }
    }
    let max = f64::from(f32::from(s.log.read(cx).max_scroll_top()));
    let offset = if s.phase == 0 {
        sweep_offset(elapsed.as_secs_f64(), SWEEP_PX_PER_S, max)
    } else {
        s.jumps.next(max)
    };
    #[allow(clippy::cast_possible_truncation, reason = "pixel offsets fit in f32")]
    let offset = px(offset as f32);
    let log = s.log.clone();
    drop(s);
    log.update(cx, |log, cx| {
        log.set_scroll_top(offset);
        cx.notify();
    });
    let state = state.clone();
    window.on_next_frame(move |window, cx| bench_frame(&state, window, cx));
}
