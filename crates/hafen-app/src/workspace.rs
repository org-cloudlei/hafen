//! The main window: sidebar navigation, the engine overview, the live container list and the
//! spike's lab pages (PLAN.md 10).
//!
//! Engine pages show only what `hafend` reports through `hafen-client`. The lab pages are the
//! Phase 0 spike's test surfaces (PLAN.md 8.3) and are labelled as such: the 100,000-line log is a
//! synthetic fixture, the terminal is a local shell on the Mac.

use std::time::SystemTime;

use hafen_ui::actions::{
    FocusNext, FocusPrevious, SelectFirst, SelectLast, SelectNext, SelectPrevious,
};
use hafen_ui::components::{
    Badge, Button, ButtonStyle, NavItem, NavList, NavSection, Switch, TabBar, Tone, card, field,
    full_value, icon, key_hint, label, status_dot, step_index,
};
use hafen_ui::gpui::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, FontWeight,
    MouseButton, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Subscription, Task,
    Window, actions, div, img, prelude::*, px,
};
use hafen_ui::icons::Icon;
use hafen_ui::log_view::{Line, LogView};
use hafen_ui::terminal::{Command as ShellCommand, TerminalView};
use hafen_ui::text_input::{TextInput, TextInputEvent};
use hafen_ui::theme::{Radius, Spacing, Theme, Type};

use crate::daemon::{Command, Container, Link, LogEvent, Op, Snapshot, Vm};
use crate::fixtures;
use crate::logs;
use crate::present::{self, START_HINT};
use crate::shared::Shared;

actions!(
    hafen,
    [
        ShowOverview,
        ShowContainers,
        ShowLogStress,
        ShowTerminal,
        ShowTextInput,
        ShowControls,
        Refresh,
        FocusFilter,
    ]
);

/// A page of the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Overview,
    Containers,
    LogStress,
    Terminal,
    TextInput,
    Controls,
}

impl Page {
    /// Spike lab pages, shown only with `--lab`.
    pub(crate) fn is_lab(self) -> bool {
        !matches!(self, Self::Overview | Self::Containers)
    }

    pub(crate) const ALL: [Self; 6] = [
        Self::Overview,
        Self::Containers,
        Self::LogStress,
        Self::Terminal,
        Self::TextInput,
        Self::Controls,
    ];

    #[must_use]
    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Containers => "containers",
            Self::LogStress => "log-stress",
            Self::Terminal => "terminal",
            Self::TextInput => "text-input",
            Self::Controls => "controls",
        }
    }

    #[must_use]
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Containers => "Containers",
            Self::LogStress => "Log stress test",
            Self::Terminal => "Terminal",
            Self::TextInput => "Text & IME",
            Self::Controls => "Controls",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Overview => Icon::Gauge,
            Self::Containers => Icon::Container,
            Self::LogStress => Icon::Lines,
            Self::Terminal => Icon::Prompt,
            Self::TextInput => Icon::Cursor,
            Self::Controls => Icon::Sliders,
        }
    }

    fn shortcut(self) -> &'static str {
        match self {
            Self::Overview => "⌘1",
            Self::Containers => "⌘2",
            Self::LogStress => "⌘3",
            Self::Terminal => "⌘4",
            Self::TextInput => "⌘5",
            Self::Controls => "⌘6",
        }
    }
}

/// The main window's root view.
pub(crate) struct Workspace {
    page: Page,
    nav_focus: FocusHandle,
    list_focus: FocusHandle,
    list_scroll: ScrollHandle,
    tabs_focus: FocusHandle,
    selected: Option<String>,
    detail_tab: usize,
    /// The selected container's log while its Logs tab is open.
    live_log: Option<LiveLog>,
    log: Option<Entity<LogView>>,
    inputs: Option<LabInputs>,
    terminal: Option<Entity<TerminalView>>,
    submitted: Option<String>,
    switch_on: bool,
    presses: u32,
    subscriptions: Vec<Subscription>,
}

struct LabInputs {
    filter: Entity<TextInput>,
    name: Entity<TextInput>,
    command: Entity<TextInput>,
}

/// Where a log subscription stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LogState {
    Streaming,
    /// Ended normally (the container stopped or was not running).
    Ended,
    /// Ended with an error.
    Failed(String),
}

/// A container log subscription shown in the Logs tab.
struct LiveLog {
    id: String,
    view: Entity<LogView>,
    /// Receives the stream; dropping it cancels the call in the link.
    _task: Task<()>,
    state: LogState,
    /// The container was seen not running since the subscription: when it runs again, the log
    /// is read again (a finished stream does not follow a restart).
    seen_stopped: bool,
    /// When the stream ended. A fast restart may never show the container stopped, so a
    /// snapshot taken after this that shows it running counts as a new run, too.
    ended_at: Option<SystemTime>,
}

impl LiveLog {
    fn rerun(&self, running: bool, updated: Option<SystemTime>) -> bool {
        rerun_log(
            self.state != LogState::Streaming,
            self.seen_stopped,
            self.ended_at,
            running,
            updated,
        )
    }
}

/// Whether a log must be read again: its stream `ended` and the container now runs a new
/// process (it was seen stopped, or a snapshot `updated` after the end shows it running).
fn rerun_log(
    ended: bool,
    seen_stopped: bool,
    ended_at: Option<SystemTime>,
    running: bool,
    updated: Option<SystemTime>,
) -> bool {
    let new_run = seen_stopped || matches!((ended_at, updated), (Some(end), Some(at)) if at > end);
    ended && running && new_run
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("page", &self.page)
            .finish_non_exhaustive()
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.nav_focus.clone()
    }
}

impl Workspace {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let subscriptions = vec![
            cx.observe_global_in::<Shared>(window, |this, _, cx| {
                this.keep_selection(cx);
                cx.notify();
            }),
            // Coming back to the window refreshes the engine state (no polling in between).
            cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    Shared::send(Command::Refresh, cx);
                }
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::install(window.appearance(), cx);
                cx.notify();
            }),
        ];
        let nav_focus = cx.focus_handle().tab_stop(true);
        window.focus(&nav_focus, cx);
        let selected = Shared::get(cx)
            .snapshot
            .containers
            .as_ref()
            .and_then(|list| list.first())
            .map(|c| c.id.clone());
        Self {
            page: Page::Overview,
            nav_focus,
            list_scroll: ScrollHandle::new(),
            list_focus: cx.focus_handle().tab_stop(true),
            tabs_focus: cx.focus_handle().tab_stop(true),
            selected,
            detail_tab: 0,
            live_log: None,
            log: None,
            inputs: None,
            terminal: None,
            submitted: None,
            switch_on: true,
            presses: 0,
            subscriptions,
        }
    }

    // Keep input entities and subscriptions out of the default launch path.
    fn init_inputs(&mut self, cx: &mut Context<'_, Self>) {
        let filter = cx.new(|cx| {
            TextInput::new("Filter log lines", "Filter lines (⌘F)", cx).with_icon(Icon::Search)
        });
        let name_input = cx.new(|cx| TextInput::new("Container name", "e.g. web-日本語", cx));
        let command_input =
            cx.new(|cx| TextInput::new("Command", "docker run --rm -it alpine sh", cx));
        self.subscriptions.extend([
            cx.subscribe(&filter, |this, _, event: &TextInputEvent, cx| {
                if let (TextInputEvent::Changed(text), Some(log)) = (event, &this.log) {
                    let text = text.clone();
                    log.update(cx, |log, cx| log.set_filter(&text, cx));
                }
            }),
            cx.subscribe(&command_input, |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(text) = event {
                    this.submitted = Some(text.clone());
                    cx.notify();
                }
            }),
            cx.subscribe(&name_input, |_, _, _: &TextInputEvent, cx| cx.notify()),
        ]);
        self.inputs = Some(LabInputs {
            filter,
            name: name_input,
            command: command_input,
        });
    }

    fn inputs(&self) -> &LabInputs {
        self.inputs
            .as_ref()
            .expect("show initializes lab inputs before rendering a lab page")
    }

    /// The stress-test log view, created on first use (generating 100,000 lines takes ~50 ms,
    /// which should not delay startup).
    pub(crate) fn ensure_log(&mut self, cx: &mut Context<'_, Self>) -> Entity<LogView> {
        self.log
            .get_or_insert_with(|| {
                cx.new(|cx| LogView::new("Synthetic stress log", fixtures::stress_log(), cx))
            })
            .clone()
    }

    /// Menu entries carry full IDs. A stale click must never target a replacement by name.
    pub(crate) fn reveal_container(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(index) = Shared::get(cx)
            .snapshot
            .containers
            .as_deref()
            .and_then(|list| list.iter().position(|c| c.id == id))
        else {
            return;
        };
        self.selected = Some(id.to_owned());
        self.detail_tab = 0;
        self.show(Page::Containers, window, cx);
        window.focus(&self.list_focus, cx);
        self.list_scroll.scroll_to_item(index);
    }

    /// Selects the container with this name and shows the given detail tab; its ID if found.
    #[cfg(feature = "snapshots")]
    pub(crate) fn show_container(
        &mut self,
        name: &str,
        tab: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<String> {
        let id = Shared::get(cx)
            .snapshot
            .containers
            .as_deref()?
            .iter()
            .find(|c| c.name == name)?
            .id
            .clone();
        self.reveal_container(&id, window, cx);
        self.detail_tab = tab;
        cx.notify();
        Some(id)
    }

    pub(crate) fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<'_, Self>) {
        if page.is_lab() && !Shared::get(cx).lab {
            return;
        }
        if matches!(page, Page::TextInput | Page::LogStress) && self.inputs.is_none() {
            self.init_inputs(cx);
        }
        self.page = page;
        match page {
            Page::LogStress => {
                self.ensure_log(cx);
            }
            Page::Terminal if self.terminal.is_none() => {
                let terminal = cx.new(|cx| TerminalView::new(ShellCommand::login_shell(), cx));
                let sub = cx.observe(&terminal, |_, _, cx| cx.notify());
                self.subscriptions.push(sub);
                self.terminal = Some(terminal);
            }
            _ => {}
        }
        // Keyboard users who switched with ⌘-number land in the page's main control.
        if !self.nav_focus.is_focused(window) {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    fn focus_page(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        match self.page {
            Page::Containers => window.focus(&self.list_focus, cx),
            Page::LogStress => {
                if let Some(log) = &self.log {
                    window.focus(&log.focus_handle(cx), cx);
                }
            }
            Page::Terminal => {
                if let Some(terminal) = &self.terminal {
                    window.focus(&terminal.focus_handle(cx), cx);
                }
            }
            Page::TextInput => window.focus(&self.inputs().name.focus_handle(cx), cx),
            Page::Overview | Page::Controls => window.focus(&self.nav_focus, cx),
        }
    }

    /// Keeps the selected container if it still exists, else selects the first one.
    fn keep_selection(&mut self, cx: &App) {
        let snapshot = &Shared::get(cx).snapshot;
        let list = snapshot.containers.as_deref().unwrap_or_default();
        if !list.iter().any(|c| Some(&c.id) == self.selected.as_ref()) {
            self.selected = list.first().map(|c| c.id.clone());
            self.list_scroll.scroll_to_item(0);
        }
    }

    fn select_container(&mut self, delta: isize, to_end: Option<bool>, cx: &mut Context<'_, Self>) {
        let snapshot = &Shared::get(cx).snapshot;
        let list = snapshot.containers.as_deref().unwrap_or_default();
        if list.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|id| list.iter().position(|c| &c.id == id))
            .unwrap_or(0);
        let next = match to_end {
            Some(false) => 0,
            Some(true) => list.len() - 1,
            None => step_index(current, delta, list.len()),
        };
        self.selected = Some(list[next].id.clone());
        self.list_scroll.scroll_to_item(next);
        cx.notify();
    }

    fn drag_area() -> Div {
        div().on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.titlebar_double_click();
            } else {
                window.start_window_move();
            }
        })
    }

    fn sidebar(&self, snapshot: &Snapshot, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let view = cx.entity().downgrade();
        let item = |page: Page, detail: Option<SharedString>| NavItem {
            id: page.id().into(),
            label: page.title().into(),
            icon: page.icon(),
            detail,
            shortcut: Some(page.shortcut().into()),
        };
        let mut sections = vec![NavSection {
            title: "".into(),
            items: vec![item(Page::Overview, None), item(Page::Containers, None)],
        }];
        if Shared::get(cx).lab {
            sections.push(NavSection {
                title: "Spike lab".into(),
                items: vec![
                    item(Page::LogStress, Some("100k".into())),
                    item(Page::Terminal, None),
                    item(Page::TextInput, None),
                    item(Page::Controls, None),
                ],
            });
        }
        let (link_text, link_tone) = match &snapshot.link {
            Link::Connected => ("Connected", Tone::Success),
            Link::Connecting => ("Connecting…", Tone::Neutral),
            Link::Disconnected { .. } => ("Offline", Tone::Neutral),
        };
        div()
            .id("sidebar")
            .role(Role::Navigation)
            .aria_label("Sidebar")
            .w(px(184.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(c.surface)
            .border_r_1()
            .border_color(c.border)
            .child(Self::drag_area().h(px(52.)).flex_none())
            .child(
                div()
                    .id("wordmark")
                    .role(Role::Image)
                    .aria_label("Hafen")
                    .pl(px(14.))
                    .pt(px(6.))
                    .pb(px(Spacing::LG))
                    .child(
                        img(hafen_ui::icons::wordmark(Theme::get(cx).mode))
                            .w(px(92.))
                            .h(px(25.)),
                    ),
            )
            .child(div().flex_1().px(px(Spacing::SM)).child(NavList::new(
                "nav",
                "Sections",
                &self.nav_focus,
                sections,
                self.page.index(),
                move |index, window, cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| this.show(Page::ALL[index], window, cx));
                    }
                },
            )))
            .child(
                div()
                    .id("link-status")
                    .role(Role::Status)
                    .aria_label(SharedString::from(format!("Daemon: {link_text}")))
                    .m(px(Spacing::SM))
                    .px(px(Spacing::SM))
                    .py(px(Spacing::SM))
                    .rounded(px(Radius::MD))
                    .flex()
                    .items_center()
                    .gap(px(Spacing::SM))
                    .text_size(px(12.))
                    .text_color(c.text_muted)
                    .child(status_dot(link_tone, cx))
                    .child(div().flex_1().child(link_text)),
            )
    }

    fn header(
        title: &str,
        subtitle: impl Into<SharedString>,
        trailing: Vec<AnyElement>,
        cx: &App,
    ) -> Div {
        let c = &Theme::get(cx).colors;
        div()
            .flex_none()
            .flex()
            .items_end()
            .gap(px(Spacing::MD))
            .px(px(Spacing::XL))
            .pt(px(Spacing::SM))
            .pb(px(Spacing::LG))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("page-title")
                            .role(Role::Heading)
                            .aria_level(1)
                            .aria_label(SharedString::from(title.to_owned()))
                            .text_size(px(Type::HEADLINE))
                            .font_weight(FontWeight::BOLD)
                            .child(title.to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(Type::BODY))
                            .text_color(c.text_muted)
                            .child(subtitle.into()),
                    ),
            )
            .children(trailing)
    }

    fn refresh_button(snapshot: &Snapshot) -> Button {
        let connected = matches!(snapshot.link, Link::Connected);
        Button::new("refresh", if connected { "Refresh" } else { "Retry now" })
            .icon(Icon::Refresh)
            .shortcut("⌘R")
            .on_press(move |_, cx| {
                Shared::send(
                    if connected {
                        Command::Refresh
                    } else {
                        Command::Reconnect
                    },
                    cx,
                );
            })
    }

    fn toolbar(page: Page, snapshot: &Snapshot, cx: &App) -> Div {
        let c = &Theme::get(cx).colors;
        div()
            .flex()
            .flex_none()
            .h(px(52.))
            .items_center()
            .pl(px(20.))
            .pr(px(Spacing::MD))
            .border_b_1()
            .border_color(c.border)
            .child(
                Self::drag_area()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(Spacing::MD))
                    .child(
                        label("page-title", page.title())
                            .role(Role::Heading)
                            .aria_level(1)
                            .text_size(px(Type::TITLE))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .when(
                        page == Page::Containers
                            && snapshot.link == Link::Connected
                            && snapshot.containers_error.is_none()
                            && snapshot
                                .containers
                                .as_ref()
                                .is_some_and(|list| !list.is_empty()),
                        |el| {
                            el.child(
                                label("counts", present::containers_line(snapshot))
                                    .text_color(c.text_muted),
                            )
                        },
                    ),
            )
            .child(Self::refresh_button(snapshot).style(ButtonStyle::Ghost))
    }

    fn engine_status(
        snapshot: &Snapshot,
        cx: &mut Context<'_, Self>,
    ) -> hafen_ui::gpui::Stateful<Div> {
        let c = Theme::get(cx).colors.clone();
        let head = present::headline(snapshot);
        div()
            .id("engine-state")
            .role(Role::Status)
            .aria_label(format!("{}. {}", head.title, head.detail))
            .flex()
            .items_center()
            .gap(px(Spacing::LG))
            .child(img("hafen.png").size(px(80.)).flex_none())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(Spacing::SM))
                            .child(
                                div()
                                    .text_size(px(Type::HEADLINE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(head.title),
                            )
                            .child(status_dot(head.tone, cx)),
                    )
                    .child(label("headline-detail", head.detail).text_color(c.text_muted)),
            )
            .when(
                snapshot.engine.is_some() && snapshot.link == Link::Connected,
                |el| {
                    let view = cx.entity().downgrade();
                    el.child(
                        Button::new("open-containers", "Show containers")
                            .icon(Icon::Container)
                            .shortcut("⌘2")
                            .on_press(move |window, cx| {
                                if let Some(view) = view.upgrade() {
                                    view.update(cx, |this, cx| {
                                        this.show(Page::Containers, window, cx);
                                    });
                                }
                            }),
                    )
                },
            )
    }

    fn overview(snapshot: &Snapshot, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let mut body = div()
            .w_full()
            .max_w(px(680.))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(Spacing::XL))
            .child(Self::engine_status(snapshot, cx));
        if let Some(engine) = &snapshot.engine {
            let section = |id, title: &'static str| {
                div()
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(c.border)
                    .pt(px(Spacing::LG))
                    .child(
                        label(id, title)
                            .role(Role::Heading)
                            .aria_level(2)
                            .font_weight(FontWeight::SEMIBOLD)
                            .pb(px(Spacing::XS)),
                    )
            };
            let value = |name, text: &str| {
                field(
                    name,
                    if text.is_empty() { "—" } else { text }.to_owned(),
                    132.,
                    cx,
                )
            };
            body = body
                .when(snapshot.link != Link::Connected, |el| {
                    el.child(label("stale", "Last known engine details").text_color(c.warning))
                })
                .child(
                    section("vm", "Virtual machine")
                        .child(value("State", engine.vm.label()))
                        .child(value("containerd", &engine.containerd_version))
                        .child(value("Data disk", &engine.data_disk)),
                )
                .child(
                    section("daemon", "Daemon")
                        .child(value("Version", &engine.version))
                        .child(value("Socket", &snapshot.socket.display().to_string()))
                        .when_some(snapshot.docker_socket.as_ref(), |el, path| {
                            el.child(value("Docker socket", &path.display().to_string()))
                        })
                        .child(value(
                            "Last event",
                            snapshot.last_event.as_deref().unwrap_or("—"),
                        )),
                );
        } else if matches!(snapshot.link, Link::Disconnected { .. }) {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Spacing::MD))
                    .border_t_1()
                    .border_color(c.border)
                    .pt(px(Spacing::XL))
                    .child(label(
                        "start-intro",
                        "Run this command in Terminal from your Hafen checkout.",
                    ))
                    .child(Self::command_line(START_HINT, cx))
                    .child(field(
                        "Socket",
                        snapshot.socket.display().to_string(),
                        64.,
                        cx,
                    )),
            );
        }
        div()
            .id("overview")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .p(px(Spacing::XXL))
            .child(div().flex_1())
            .child(body)
            .child(div().flex_1().flex_grow(2.))
            .into_any_element()
    }

    fn command_line(command: &str, cx: &App) -> Div {
        let c = &Theme::get(cx).colors;
        let copied = command.to_owned();
        div()
            .flex()
            .items_center()
            .gap(px(Spacing::MD))
            .max_w_full()
            .rounded(px(Radius::MD))
            .bg(c.surface)
            .p(px(Spacing::MD))
            .child(
                label("command", command.to_owned())
                    .flex_1()
                    .min_w_0()
                    .font_family(Theme::get(cx).mono_font.clone())
                    .text_size(px(Type::MONO)),
            )
            .child(
                Button::new("copy-command", "Copy")
                    .description("Copy the command")
                    .on_press(move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    }),
            )
    }

    /// The empty list with a copyable `docker run` against this engine's Docker socket.
    fn first_container(command: &str, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Spacing::MD))
            .p(px(Spacing::XL))
            .child(icon(Icon::Container, 44., c.accent))
            .child(
                label("empty-title", "No containers yet")
                    .text_size(px(Type::TITLE))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                label(
                    "empty-detail",
                    "Run this command in Terminal to start an nginx container.",
                )
                .text_color(c.text_muted),
            )
            .child(
                div()
                    .w_full()
                    .max_w(px(610.))
                    .child(Self::command_line(command, cx)),
            )
            .child(
                label("empty-hint", "Then open http://localhost:8080 on this Mac.")
                    .text_size(px(Type::CAPTION))
                    .text_color(c.text_faint),
            )
            .into_any_element()
    }

    fn container_row(
        container: &Container,
        index: usize,
        total: usize,
        selected: bool,
        keyboard_focus: bool,
        view: hafen_ui::gpui::WeakEntity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let theme = Theme::get(cx);
        let c = theme.colors.clone();
        let id = container.id.clone();
        div()
            .id(SharedString::from(format!(
                "container-{}",
                container.short_id()
            )))
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(format!(
                "{}, {}, {}",
                container.name, container.image, container.status
            )))
            .aria_selected(selected)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(total)
            .when(selected, StatefulInteractiveElement::aria_active_descendant)
            .px(px(Spacing::SM))
            .h(px(56.))
            .flex_none()
            .border_2()
            .border_color(hafen_ui::gpui::transparent_black())
            .flex()
            .items_center()
            .gap(px(Spacing::MD))
            .rounded(px(Radius::MD))
            .cursor_pointer()
            .when(selected, |el| el.bg(c.selected))
            .when(!selected, |el| el.hover(|s| s.bg(c.hover)))
            .when(selected && keyboard_focus, |el| {
                el.border_2().border_color(c.focus_ring)
            })
            .active(|s| s.bg(c.selection))
            .child(status_dot(present::container_tone(container), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .text_ellipsis_middle()
                            .child(container.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(Type::CAPTION))
                            .text_color(c.text_muted)
                            .truncate()
                            .text_ellipsis_middle()
                            .child(container.image.clone()),
                    ),
            )
            .on_click(move |_, window, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        this.selected = Some(id.clone());
                        window.focus(&this.list_focus, cx);
                        cx.notify();
                    });
                }
            })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one declarative element tree: list, empty states, detail"
    )]
    fn containers(
        &self,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let list = snapshot.containers.as_deref().unwrap_or_default();
        if snapshot.link != Link::Connected && list.is_empty() {
            return Self::overview(snapshot, cx);
        }
        let empty_state = |title: &str, detail: String| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(Spacing::SM))
                .text_color(c.text_muted)
                .child(icon(Icon::Container, 44., c.accent))
                .child(
                    label("empty-title", title.to_owned())
                        .text_size(px(Type::TITLE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text),
                )
                .child(
                    label("empty-description", detail)
                        .max_w(px(460.))
                        .text_center(),
                )
                .into_any_element()
        };
        let content = if snapshot.containers.is_none() {
            match &snapshot.containers_error {
                Some(error) => empty_state("Couldn’t load containers", error.clone()),
                None => empty_state("Loading containers…", String::new()),
            }
        } else if let Some(error) = &snapshot.containers_error
            && list.is_empty()
        {
            empty_state("Couldn’t refresh containers", error.clone())
        } else if list.is_empty() {
            let vm_running = snapshot
                .engine
                .as_ref()
                .is_some_and(|e| e.vm == Vm::Running);
            match (&snapshot.link, vm_running, &snapshot.docker_socket) {
                (Link::Connected, true, Some(docker)) => {
                    Self::first_container(&present::docker_example(docker), cx)
                }
                (Link::Connected, true, None) => empty_state(
                    "No containers yet",
                    "Run one with the docker CLI against this hafend's Docker socket.".to_owned(),
                ),
                (Link::Connected, false, _) => empty_state(
                    "No containers",
                    "Containers run in the VM, which is not running.".to_owned(),
                ),
                _ => empty_state("No containers", String::new()),
            }
        } else {
            let total = list.len();
            let selected = self.selected.clone();
            let keyboard_focus =
                self.list_focus.is_focused(window) && window.last_input_was_keyboard();
            let view = cx.entity().downgrade();
            let rows: Vec<AnyElement> = list
                .iter()
                .enumerate()
                .map(|(i, container)| {
                    Self::container_row(
                        container,
                        i,
                        total,
                        selected.as_ref() == Some(&container.id),
                        keyboard_focus,
                        view.clone(),
                        cx,
                    )
                    .into_any_element()
                })
                .collect();
            let detail = list
                .iter()
                .find(|c| Some(&c.id) == selected.as_ref())
                .map(|container| self.container_detail(container, snapshot, cx));
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .id("container-list")
                        .track_scroll(&self.list_scroll)
                        .role(Role::ListBox)
                        .aria_label("Containers")
                        .key_context("List")
                        .track_focus(&self.list_focus)
                        .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| {
                            this.select_container(-1, None, cx);
                        }))
                        .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                            this.select_container(1, None, cx);
                        }))
                        .on_action(cx.listener(|this, _: &SelectFirst, _, cx| {
                            this.select_container(0, Some(false), cx);
                        }))
                        .on_action(cx.listener(|this, _: &SelectLast, _, cx| {
                            this.select_container(0, Some(true), cx);
                        }))
                        .w((window.viewport_size().width * 0.235).clamp(px(200.), px(360.)))
                        .flex_none()
                        .overflow_y_scroll()
                        .p(px(Spacing::SM))
                        .border_r_1()
                        .border_color(c.border)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(rows),
                )
                .children(detail)
                .into_any_element()
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .when(!list.is_empty(), |el| {
                let warning = if snapshot.link == Link::Connected {
                    snapshot.containers_error.as_ref().map(|error| {
                        format!("Showing the last known container states. Refresh failed: {error}")
                    })
                } else {
                    Some("Offline. Showing the last known container states.".to_owned())
                };
                el.when_some(warning, |el, warning| {
                    el.child(
                        label("stale-list", warning)
                            .role(Role::Alert)
                            .text_color(c.warning)
                            .px(px(Spacing::LG))
                            .py(px(Spacing::SM)),
                    )
                })
            })
            .child(content)
            .into_any_element()
    }

    /// Keeps the log subscription in step with what is shown: the selected container's Logs tab
    /// while connected, nothing otherwise.
    fn sync_logs(&mut self, cx: &mut Context<'_, Self>) {
        let snapshot = &Shared::get(cx).snapshot;
        let container = (self.page == Page::Containers
            && self.detail_tab == 1
            && snapshot.link == Link::Connected)
            .then(|| {
                snapshot
                    .containers
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .find(|c| Some(&c.id) == self.selected.as_ref())
            })
            .flatten()
            .cloned();
        let Some(container) = container else {
            self.live_log = None;
            return;
        };
        let running = container.is_running();
        let updated = Shared::get(cx).snapshot.updated;
        match &mut self.live_log {
            Some(live) if live.id == container.id => {
                if !running {
                    live.seen_stopped = true;
                }
                if live.rerun(running, updated) {
                    let view = live.view.clone();
                    self.subscribe_logs(&container, Some(view), cx);
                }
            }
            _ => self.subscribe_logs(&container, None, cx),
        }
    }

    fn subscribe_logs(
        &mut self,
        container: &Container,
        view: Option<Entity<LogView>>,
        cx: &mut Context<'_, Self>,
    ) {
        let view = if let Some(view) = view {
            view.update(cx, LogView::clear);
            view
        } else {
            let label = format!("Log of {}", container.name);
            cx.new(|cx| LogView::new(label, Vec::new(), cx))
        };
        let mut events = Shared::get(cx).link.logs(container.id.clone(), logs::TAIL);
        let target = view.clone();
        let task = cx.spawn(async move |this, cx| {
            let mut assembler = logs::Assembler::default();
            loop {
                let Some(first) = events.recv().await else {
                    // The link dropped the request: not connected any more.
                    let rest = assembler.finish();
                    this.update(cx, |this, cx| {
                        this.log_batch(
                            &target,
                            rest,
                            Some(LogState::Failed("not connected".to_owned())),
                            cx,
                        );
                    })
                    .ok();
                    return;
                };
                // Take whatever else is already queued, so a burst is one update.
                let mut lines: Vec<Line> = Vec::new();
                let mut end = None;
                let queued = std::iter::from_fn(|| events.try_recv().ok());
                for event in std::iter::once(first).chain(queued) {
                    match event {
                        LogEvent::Chunk { data, stderr } => {
                            lines.extend(assembler.push(&data, stderr));
                        }
                        LogEvent::End(error) => {
                            lines.extend(assembler.finish());
                            end = Some(error.map_or(LogState::Ended, LogState::Failed));
                            break;
                        }
                    }
                }
                let ended = end.is_some();
                let alive = this
                    .update(cx, |this, cx| this.log_batch(&target, lines, end, cx))
                    .is_ok();
                if ended || !alive {
                    return;
                }
            }
        });
        self.live_log = Some(LiveLog {
            id: container.id.clone(),
            view,
            _task: task,
            state: LogState::Streaming,
            seen_stopped: !container.is_running(),
            ended_at: None,
        });
    }

    fn log_batch(
        &mut self,
        view: &Entity<LogView>,
        lines: Vec<Line>,
        end: Option<LogState>,
        cx: &mut Context<'_, Self>,
    ) {
        view.update(cx, |log, cx| log.append(lines, logs::CAPACITY, cx));
        if let Some(end) = end
            && let Some(live) = self.live_log.as_mut().filter(|l| &l.view == view)
        {
            live.state = end;
            live.ended_at = Some(SystemTime::now());
            cx.notify();
        }
    }

    /// Start, or Stop and Restart, for the selected container.
    fn container_actions(container: &Container, snapshot: &Snapshot) -> Div {
        let connected = snapshot.link == Link::Connected && snapshot.containers_error.is_none();
        let busy = snapshot.busy.get(&container.id).copied();
        let button = |op: Op, label: &'static str, icon_name: Icon, style: ButtonStyle| {
            let id = container.id.clone();
            let label = match busy {
                Some(current) if current == op => current.progress(),
                _ => label,
            };
            Button::new(SharedString::from(format!("action-{}", op.verb())), label)
                .icon(icon_name)
                .style(style)
                .description(format!("{label} {}", container.name))
                .disabled(!connected || busy.is_some())
                .on_press(move |_, cx| {
                    Shared::send(Command::Container { id: id.clone(), op }, cx);
                })
        };
        let row = div().flex().flex_none().gap(px(Spacing::SM));
        if container.is_running() {
            row.child(button(Op::Stop, "Stop", Icon::Stop, ButtonStyle::Secondary))
                .child(button(
                    Op::Restart,
                    "Restart",
                    Icon::Refresh,
                    ButtonStyle::Secondary,
                ))
        } else {
            row.child(button(Op::Start, "Start", Icon::Play, ButtonStyle::Primary))
        }
    }

    fn logs_panel(&self, container: &Container, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let Some(live) = self.live_log.as_ref().filter(|l| l.id == container.id) else {
            return div()
                .id("container-logs")
                .role(Role::TabPanel)
                .aria_label("Logs")
                .flex_1()
                .p(px(Spacing::XL))
                .child(label("logs-state", "Not connected to hafend.").text_color(c.text_muted))
                .into_any_element();
        };
        let (shown, empty) = {
            let model = live.view.read(cx).model();
            (model.total(), model.is_empty())
        };
        let state = match (&live.state, container.is_running()) {
            (LogState::Streaming, true) => {
                format!("Following new output · {} lines", present::grouped(shown))
            }
            (LogState::Streaming, false) => "Reading the log…".to_owned(),
            (LogState::Ended, true) => {
                "Stream ended; it resumes when the container runs again".to_owned()
            }
            (LogState::Ended, false) => format!(
                "Not running · {} lines (the last {} entries, at most {})",
                present::grouped(shown),
                present::grouped(logs::TAIL as usize),
                present::grouped(logs::CAPACITY)
            ),
            (LogState::Failed(error), _) => format!("Log unavailable: {error}"),
        };
        div()
            .id("container-logs")
            .role(Role::TabPanel)
            .aria_label("Logs")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(Spacing::SM))
            .p(px(Spacing::MD))
            .child(
                label("logs-state", state)
                    .px(px(Spacing::SM))
                    .text_size(px(Type::CAPTION))
                    .text_color(c.text_faint),
            )
            .child(if empty && live.state != LogState::Streaming {
                label("logs-empty", "No output.")
                    .p(px(Spacing::SM))
                    .text_color(c.text_muted)
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(live.view.clone())
                    .into_any_element()
            })
            .into_any_element()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one declarative element tree: header, actions, tabs"
    )]
    fn container_detail(
        &self,
        container: &Container,
        snapshot: &Snapshot,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let view = cx.entity().downgrade();
        let tabs = TabBar::new(
            "container-tabs",
            "Container details",
            &self.tabs_focus,
            vec![
                ("Overview".into(), Icon::Gauge),
                ("Logs".into(), Icon::Lines),
            ],
            self.detail_tab,
            move |index, _, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        this.detail_tab = index;
                        cx.notify();
                    });
                }
            },
        )
        .trailing(Badge::new(
            container.state.clone(),
            present::container_tone(container),
        ));
        let field = |label: &str, value: String| field(label, value, 90., cx);
        let body = if self.detail_tab == 0 {
            div()
                .id("container-overview")
                .role(Role::TabPanel)
                .aria_label("Overview")
                .p(px(Spacing::LG))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(field("ID", container.short_id().to_owned()))
                .child(field("Image", container.image.clone()))
                .child(field("Status", container.status.clone()))
                .child(field(
                    "Ports",
                    if container.ports.is_empty() {
                        "—".to_owned()
                    } else {
                        container.ports.join(", ")
                    },
                ))
                .into_any_element()
        } else {
            self.logs_panel(container, cx)
        };
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .px(px(Spacing::LG))
                    .pt(px(Spacing::LG))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(Spacing::MD))
                    .child(
                        label("selected-name", container.name.clone())
                            .tooltip(full_value(container.name.clone().into()))
                            .role(Role::Heading)
                            .aria_level(2)
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .text_size(px(Type::TITLE + 1.))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(Self::container_actions(container, snapshot)),
            )
            .when_some(
                snapshot
                    .action_error
                    .as_ref()
                    .filter(|(id, _)| *id == container.id)
                    .map(|(_, message)| message.clone()),
                |el, message| {
                    el.child(
                        label("action-error", format!("Could not complete: {message}"))
                            .role(Role::Alert)
                            .mx(px(Spacing::LG))
                            .mt(px(Spacing::SM))
                            .px(px(Spacing::MD))
                            .py(px(Spacing::SM))
                            .rounded(px(Radius::MD))
                            .bg(c.danger.opacity(0.1))
                            .text_color(c.danger),
                    )
                },
            )
            .child(tabs)
            .child(body)
            .into_any_element()
    }

    fn lab_badge() -> AnyElement {
        Badge::new("Spike lab · not engine data", Tone::Accent).into_any_element()
    }

    fn log_stress(&mut self, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let log = self.ensure_log(cx);
        let (shown, total) = {
            let model = log.read(cx).model();
            (model.len(), model.total())
        };
        let subtitle = format!(
            "Synthetic fixture: {} generated lines, {} shown. Virtualized: only visible rows are laid out.",
            present::grouped(total),
            present::grouped(shown)
        );
        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .child(Self::header(
                "Log stress test",
                subtitle,
                vec![Self::lab_badge()],
                cx,
            ))
            .child(
                div()
                    .px(px(Spacing::XL))
                    .pb(px(Spacing::MD))
                    .flex()
                    .items_center()
                    .gap(px(Spacing::MD))
                    .child(div().w(px(360.)).child(self.inputs().filter.clone()))
                    .child(
                        div()
                            .text_size(px(Type::CAPTION))
                            .text_color(c.text_faint)
                            .child("↑↓ PgUp PgDn Home End move the current line"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(Spacing::XL))
                    .pb(px(Spacing::XL))
                    .child(log),
            )
            .into_any_element()
    }

    fn terminal_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let title = self
            .terminal
            .as_ref()
            .map_or_else(|| "shell".into(), |t| t.read(cx).title().clone());
        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .child(Self::header(
                "Terminal",
                format!("{title} · a local shell on this Mac (not in a container). Ctrl-Tab leaves the terminal."),
                vec![Self::lab_badge()],
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(Spacing::XL))
                    .pb(px(Spacing::XL))
                    .children(self.terminal.clone()),
            )
            .into_any_element()
    }

    fn text_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let name = self.inputs().name.read(cx).state().clone();
        let marked = name.marked.is_some();
        let label = |text: &str| {
            div()
                .text_size(px(Type::CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.text_muted)
                .child(text.to_owned())
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .child(Self::header(
                "Text & IME",
                "Single-line fields with input methods, the clipboard and macOS editing shortcuts",
                vec![Self::lab_badge()],
                cx,
            ))
            .child(
                div()
                    .id("text-page")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(Spacing::XL))
                    .pb(px(Spacing::XL))
                    .flex()
                    .flex_col()
                    .gap(px(Spacing::LG))
                    .child(
                        card("fields", "Fields", cx)
                            .child(label("Container name"))
                            .child(self.inputs().name.clone())
                            .child(
                                div()
                                    .text_size(px(Type::CAPTION))
                                    .text_color(c.text_faint)
                                    .child(format!(
                                        "{} chars · {} UTF-16 units · {}",
                                        name.text.chars().count(),
                                        name.utf16_len(),
                                        if marked { "composing (marked text)" } else { "committed" }
                                    )),
                            )
                            .child(label("Command (Return submits)"))
                            .child(self.inputs().command.clone())
                            .when_some(self.submitted.clone(), |el, text| {
                                el.child(
                                    div()
                                        .id("submitted")
                                        .role(Role::Status)
                                        .aria_label(SharedString::from(format!("Submitted: {text}")))
                                        .text_color(c.success)
                                        .child(format!("Submitted: {text}")),
                                )
                            }),
                    )
                    .child(
                        card("ime-howto", "What to try", cx)
                            .text_color(c.text_muted)
                            .child("• Japanese: switch to an input source such as Japanese – Romaji, type “nihon”, pick 日本 with Space and commit with Return.")
                            .child("• Accents: hold a letter (e → é) or use ⌥E then E.")
                            .child("• Emoji & symbols: ⌃⌘Space opens the character viewer.")
                            .child("• Editing: ⌘A ⌘C ⌘X ⌘V, ⌥← ⌥→ by word, ⌘← ⌘→ to the ends, ⌥⌫ deletes a word.")
                            .child(div().pt(px(Spacing::XS)).flex().gap(px(Spacing::SM)).children([
                                key_hint("⌃⌘Space", cx).into_any_element(),
                                key_hint("⌥←", cx).into_any_element(),
                                key_hint("⌘V", cx).into_any_element(),
                            ])),
                    ),
            )
            .into_any_element()
    }

    fn controls_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let c = Theme::get(cx).colors.clone();
        let view = cx.entity().downgrade();
        let press = {
            let view = view.clone();
            move |_: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        this.presses += 1;
                        cx.notify();
                    });
                }
            }
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .child(Self::header(
                "Controls",
                "Every control is reachable with Tab and named for VoiceOver",
                vec![Self::lab_badge()],
                cx,
            ))
            .child(
                div()
                    .id("controls-page")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(Spacing::XL))
                    .pb(px(Spacing::XL))
                    .flex()
                    .flex_col()
                    .gap(px(Spacing::LG))
                    .child(
                        card("buttons", "Buttons", cx)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(Spacing::SM))
                                    .child(Button::new("primary", "Primary").style(ButtonStyle::Primary).on_press(press.clone()))
                                    .child(Button::new("secondary", "Secondary").on_press(press.clone()))
                                    .child(Button::new("ghost", "Ghost").style(ButtonStyle::Ghost).on_press(press))
                                    .child(Button::new("disabled", "Disabled").disabled(true)),
                            )
                            .child(
                                div()
                                    .id("press-count")
                                    .role(Role::Status)
                                    .aria_label(SharedString::from(format!("Pressed {} times", self.presses)))
                                    .text_color(c.text_muted)
                                    .child(format!(
                                        "Pressed {} time{} (click, Return or Space)",
                                        self.presses,
                                        if self.presses == 1 { "" } else { "s" }
                                    )),
                            ),
                    )
                    .child(
                        card("toggles", "Switches and badges", cx)
                            .child(Switch::new("follow", "Follow new log lines", self.switch_on).on_toggle({
                                let view = view.clone();
                                move |on, _, cx| {
                                    if let Some(view) = view.upgrade() {
                                        view.update(cx, |this, cx| {
                                            this.switch_on = on;
                                            cx.notify();
                                        });
                                    }
                                }
                            }))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(Spacing::SM))
                                    .child(Badge::new("Running", Tone::Success))
                                    .child(Badge::new("Starting", Tone::Warning))
                                    .child(Badge::new("Failed", Tone::Danger))
                                    .child(Badge::new("Stopped", Tone::Neutral)),
                            ),
                    )
                    .child(
                        card("keyboard", "Keyboard", cx)
                            .text_color(c.text_muted)
                            .child("Tab / Shift-Tab move focus; the ring appears only for keyboard focus.")
                            .child("↑ ↓ move within lists and the sidebar, ← → switch tabs.")
                            .child("⌘1–⌘6 switch pages, ⌘R refreshes, ⌘F filters the log, ⌘W closes the window (Hafen stays in the menu bar)."),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.sync_logs(cx);
        let theme = Theme::get(cx).clone();
        let snapshot = Shared::get(cx).snapshot.clone();
        let page = match self.page {
            Page::Overview => Self::overview(&snapshot, cx),
            Page::Containers => self.containers(&snapshot, window, cx),
            Page::LogStress => self.log_stress(cx),
            Page::Terminal => self.terminal_page(cx),
            Page::TextInput => self.text_page(cx),
            Page::Controls => self.controls_page(cx),
        };
        div()
            .id("workspace")
            .key_context("Workspace")
            .size_full()
            .flex()
            .font_family(theme.ui_font.clone())
            .text_size(px(Type::BODY))
            .bg(theme.colors.background)
            .text_color(theme.colors.text)
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &ShowOverview, window, cx| {
                this.show(Page::Overview, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowContainers, window, cx| {
                this.show(Page::Containers, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowLogStress, window, cx| {
                this.show(Page::LogStress, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowTerminal, window, cx| {
                this.show(Page::Terminal, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowTextInput, window, cx| {
                this.show(Page::TextInput, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowControls, window, cx| {
                this.show(Page::Controls, window, cx);
            }))
            .on_action(cx.listener(|_, _: &Refresh, _, cx| {
                let connected = matches!(Shared::get(cx).snapshot.link, Link::Connected);
                Shared::send(
                    if connected {
                        Command::Refresh
                    } else {
                        Command::Reconnect
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                this.show(Page::LogStress, window, cx);
                if this.page == Page::LogStress {
                    window.focus(&this.inputs().filter.focus_handle(cx), cx);
                }
            }))
            .child(self.sidebar(&snapshot, cx))
            .child(
                div()
                    .id("main")
                    .role(Role::Main)
                    .aria_label(SharedString::from(self.page.title()))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .when(!self.page.is_lab(), |el| {
                        el.child(Self::toolbar(self.page, &snapshot, cx))
                    })
                    .when(self.page.is_lab(), |el| {
                        el.child(Self::drag_area().h(px(40.)).flex_none())
                    })
                    .child(page),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use hafen_ui::gpui::{TestAppContext, VisualTestContext};
    use hafen_ui::theme::{Mode, Theme};

    use super::*;
    use crate::daemon::{Container, DaemonLink, Engine, Link, Snapshot, Vm};

    fn container(id: &str, name: &str, state: &str) -> Container {
        Container {
            id: format!("{id}{}", "0".repeat(64 - id.len())),
            name: name.to_owned(),
            image: "nginx:alpine".to_owned(),
            state: state.to_owned(),
            status: if state == "running" {
                "Up 3 minutes"
            } else {
                "Exited (0) 1 hour ago"
            }
            .to_owned(),
            ports: vec!["127.0.0.1:8080->80/tcp".to_owned()],
        }
    }

    #[test]
    fn a_log_is_read_again_only_for_a_new_run() {
        let end = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let before = Some(end - Duration::from_secs(1));
        let after = Some(end + Duration::from_secs(1));
        // Still streaming: never.
        assert!(!rerun_log(false, true, None, true, after));
        // Ended, container seen stopped and running again.
        assert!(rerun_log(true, true, Some(end), true, before));
        // A fast restart: never seen stopped, but a refresh after the end shows it running.
        assert!(rerun_log(true, false, Some(end), true, after));
        // The last refresh predates the end: it says nothing about a new run.
        assert!(!rerun_log(true, false, Some(end), true, before));
        // Not running: wait for the next start.
        assert!(!rerun_log(true, true, Some(end), false, after));
    }

    fn connected() -> Snapshot {
        let mut snapshot = Snapshot::new(PathBuf::from("/tmp/hafen-app-test.sock"));
        snapshot.link = Link::Connected;
        snapshot.engine = Some(Engine {
            version: "0.0.0".to_owned(),
            vm: Vm::Running,
            vm_error: String::new(),
            containerd_version: "v2.1.4".to_owned(),
            containerd_error: String::new(),
            data_disk: "Mounted, 1.2 GB of 64.0 GB used".to_owned(),
        });
        snapshot.containers = Some(vec![
            container("aaaa", "web", "running"),
            container("bbbb", "db", "exited"),
        ]);
        snapshot
    }

    fn disconnected() -> Snapshot {
        let mut snapshot = Snapshot::new(PathBuf::from("/tmp/hafen-app-test.sock"));
        snapshot.link = Link::Disconnected {
            reason: "hafend is not running (no socket)".to_owned(),
            retry_in: Duration::from_secs(4),
        };
        snapshot
    }

    fn open(
        snapshot: Snapshot,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        open_with(snapshot, true, cx)
    }

    fn open_with(
        snapshot: Snapshot,
        lab: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(Theme::new(Mode::Light));
            hafen_ui::actions::bind_keys(cx);
            crate::app::bind_app_keys(lab, cx);
            // GPUI's deterministic scheduler must never be woken by a daemon thread.
            let (link, _) = DaemonLink::isolated(snapshot.clone());
            cx.set_global(Shared {
                link,
                snapshot,
                lab,
            });
        });
        let (view, cx) = cx.add_window_view(Workspace::new);
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        (view, cx)
    }

    fn tree(cx: &mut VisualTestContext) -> String {
        cx.run_until_parked();
        cx.update(|window, _| window.debug_a11y_tree_json())
            .expect("a11y tree")
    }

    /// The accessibility tree as (role, label, selected) per node, in tree order.
    fn nodes(cx: &mut VisualTestContext) -> Vec<(String, String, Option<bool>)> {
        let json: serde_json::Value = serde_json::from_str(&tree(cx)).expect("a11y json");
        let nodes = json["nodes"].as_object().expect("nodes");
        let mut out = Vec::new();
        let mut stack = vec![json["root"].as_str().expect("root").to_owned()];
        while let Some(id) = stack.pop() {
            let node = &nodes[&id];
            let aria = &node["aria"];
            out.push((
                aria["role"].as_str().unwrap_or_default().to_owned(),
                aria["label"].as_str().unwrap_or_default().to_owned(),
                aria["selected"].as_bool(),
            ));
            if let Some(children) = node["children"].as_array() {
                stack.extend(
                    children
                        .iter()
                        .rev()
                        .filter_map(|c| c.as_str().map(str::to_owned)),
                );
            }
        }
        out
    }

    fn has(nodes: &[(String, String, Option<bool>)], role: &str, label: &str) -> bool {
        nodes.iter().any(|(r, l, _)| r == role && l == label)
    }

    fn selected(nodes: &[(String, String, Option<bool>)], role: &str) -> Vec<String> {
        nodes
            .iter()
            .filter(|(r, _, s)| r == role && *s == Some(true))
            .map(|(_, l, _)| l.clone())
            .collect()
    }

    #[hafen_ui::gpui::test]
    fn sidebar_is_a_keyboard_listbox_of_pages(cx: &mut TestAppContext) {
        let (_view, cx) = open(connected(), cx);
        let n = nodes(cx);
        assert!(has(&n, "Navigation", "Sidebar"));
        assert!(has(&n, "Image", "Hafen"));
        assert!(has(&n, "ListBox", "Sections"));
        assert_eq!(selected(&n, "ListBoxOption"), ["Overview"]);
        assert!(has(&n, "Heading", "Overview"));
        // The sidebar holds focus at start; arrows move between pages.
        cx.simulate_keystrokes("down");
        let n = nodes(cx);
        assert_eq!(selected(&n, "ListBoxOption")[0], "Containers");
        assert!(has(&n, "Heading", "Containers"));
        cx.simulate_keystrokes("end");
        assert!(has(&nodes(cx), "Heading", "Controls"));
        cx.simulate_keystrokes("home");
        assert!(has(&nodes(cx), "Heading", "Overview"));
    }

    #[hafen_ui::gpui::test]
    fn page_shortcuts_switch_pages(cx: &mut TestAppContext) {
        let (_view, cx) = open(connected(), cx);
        for (keys, title) in [
            ("cmd-2", "Containers"),
            ("cmd-3", "Log stress test"),
            ("cmd-5", "Text & IME"),
            ("cmd-6", "Controls"),
            ("cmd-1", "Overview"),
        ] {
            cx.simulate_keystrokes(keys);
            assert!(has(&nodes(cx), "Heading", title), "{keys} → {title}");
        }
    }

    #[hafen_ui::gpui::test]
    fn live_containers_are_listed_with_detail_tabs(cx: &mut TestAppContext) {
        let (_view, cx) = open(connected(), cx);
        cx.simulate_keystrokes("cmd-2");
        let n = nodes(cx);
        assert!(has(&n, "ListBox", "Containers"));
        assert!(has(&n, "ListBoxOption", "web, nginx:alpine, Up 3 minutes"));
        assert!(has(
            &n,
            "ListBoxOption",
            "db, nginx:alpine, Exited (0) 1 hour ago"
        ));
        // The first container is selected and its detail shows.
        assert!(
            selected(&n, "ListBoxOption").contains(&"web, nginx:alpine, Up 3 minutes".to_owned())
        );
        assert!(has(&n, "TabList", "Container details"), "{n:?}");
        // Arrow keys in the list select the next container.
        cx.simulate_keystrokes("tab tab down");
        let n = nodes(cx);
        assert!(
            selected(&n, "ListBoxOption")
                .contains(&"db, nginx:alpine, Exited (0) 1 hour ago".to_owned()),
            "{n:?}"
        );
    }

    #[hafen_ui::gpui::test]
    fn keyboard_scrolls_to_the_selected_row(cx: &mut TestAppContext) {
        let mut snapshot = connected();
        snapshot.containers = Some(
            (0..80)
                .map(|i| container(&format!("{i:012x}"), &format!("service-{i}"), "running"))
                .collect(),
        );
        let (view, cx) = open_with(snapshot, false, cx);
        cx.simulate_keystrokes("cmd-2 tab tab end");
        assert!(has(&nodes(cx), "Heading", "service-79"));
        assert!(cx.update(|_, cx| view.read(cx).list_scroll.top_item()) > 0);
        cx.simulate_keystrokes("home");
        assert!(has(&nodes(cx), "Heading", "service-0"));
        assert_eq!(cx.update(|_, cx| view.read(cx).list_scroll.top_item()), 0);
    }

    #[hafen_ui::gpui::test]
    fn menu_selects_by_full_id_and_ignores_removed_containers(cx: &mut TestAppContext) {
        let mut snapshot = connected();
        let other = container("bbbb", "api", "running");
        snapshot.containers.as_mut().unwrap()[1] = other.clone();
        let (_, cx) = open_with(snapshot, false, cx);
        let handle = cx.update(|window, _| window.window_handle().downcast::<Workspace>().unwrap());
        for id in [other.id.as_str(), "aaaa", "removed"] {
            cx.cx.update(|cx| {
                crate::app::simulate_status_click(handle, &format!("container:{id}"), cx);
            });
            assert!(has(&nodes(cx), "Heading", "api"));
            assert!(
                selected(&nodes(cx), "ListBoxOption")
                    .contains(&"api, nginx:alpine, Up 3 minutes".to_owned())
            );
        }
    }

    #[hafen_ui::gpui::test]
    fn stale_lists_show_an_alert_and_skip_actions(cx: &mut TestAppContext) {
        let mut snapshot = connected();
        snapshot.containers_error = Some("unavailable".into());
        let (_, cx) = open_with(snapshot, false, cx);
        cx.simulate_keystrokes("cmd-2 tab tab tab right");
        let n = nodes(cx);
        assert!(has(
            &n,
            "Alert",
            "Showing the last known container states. Refresh failed: unavailable"
        ));
        assert_eq!(selected(&n, "Tab"), ["Logs"]);
    }

    #[hafen_ui::gpui::test]
    fn keyboard_operates_actions_and_switches_detail_tabs(cx: &mut TestAppContext) {
        let (_, cx) = open_with(connected(), false, cx);
        let (link, mut commands) = DaemonLink::isolated(connected());
        cx.update(|_, cx| cx.global_mut::<Shared>().link = link);
        cx.simulate_keystrokes("cmd-2 tab tab tab enter tab space");
        for expected in [Op::Stop, Op::Restart] {
            assert!(
                matches!(commands.try_recv(), Ok(Command::Container { id, op })
                if id == container("aaaa", "web", "running").id && op == expected)
            );
        }
        cx.simulate_keystrokes("tab right");
        assert_eq!(selected(&nodes(cx), "Tab"), ["Logs"]);
        assert!(has(&nodes(cx), "TabPanel", "Logs"));
        assert!(matches!(commands.try_recv(), Ok(Command::Logs { .. })));
        cx.simulate_keystrokes("left");
        assert_eq!(selected(&nodes(cx), "Tab"), ["Overview"]);
        cx.simulate_keystrokes("shift-tab shift-tab shift-tab down tab enter");
        assert!(
            matches!(commands.try_recv(), Ok(Command::Container { id, op: Op::Start })
            if id == container("bbbb", "db", "exited").id)
        );
    }

    #[hafen_ui::gpui::test]
    fn disconnected_state_offers_reconnect_and_no_containers(cx: &mut TestAppContext) {
        let (_view, cx) = open(disconnected(), cx);
        let n = nodes(cx);
        assert!(has(&n, "Button", "Retry now"), "{n:?}");
        assert!(has(&n, "Label", "cargo xtask dev"), "{n:?}");
        cx.simulate_keystrokes("cmd-2");
        let n = nodes(cx);
        assert!(
            !n.iter().any(|(_, l, _)| l.contains("nginx")),
            "no stale containers: {n:?}"
        );
    }

    #[hafen_ui::gpui::test]
    fn spike_lab_pages_are_marked_as_sample_data(cx: &mut TestAppContext) {
        let (_view, cx) = open(connected(), cx);
        cx.simulate_keystrokes("cmd-3");
        let n = nodes(cx);
        assert!(
            n.iter().any(|(_, l, _)| l.contains("not engine data")),
            "{n:?}"
        );
        assert!(
            n.iter()
                .any(|(r, l, _)| r == "Log" && l.starts_with("Synthetic stress log")),
            "{n:?}"
        );
    }

    #[hafen_ui::gpui::test]
    fn lab_pages_are_hidden_by_default(cx: &mut TestAppContext) {
        let (_view, cx) = open_with(connected(), false, cx);
        let n = nodes(cx);
        assert!(
            !n.iter()
                .any(|(_, l, _)| l == "Log stress test" || l == "Controls"),
            "{n:?}"
        );
        cx.simulate_keystrokes("end");
        assert!(has(&nodes(cx), "Heading", "Containers"));
        // Lab shortcuts are not bound, and the page cannot be shown directly either.
        cx.simulate_keystrokes("cmd-3");
        assert!(has(&nodes(cx), "Heading", "Containers"));
    }

    #[hafen_ui::gpui::test]
    fn empty_list_offers_a_docker_example_for_this_engine(cx: &mut TestAppContext) {
        let mut snapshot = connected();
        snapshot.containers = Some(Vec::new());
        snapshot.docker_socket = Some(PathBuf::from("/tmp/hafen-app-test/docker.sock"));
        let (_view, cx) = open_with(snapshot, false, cx);
        cx.simulate_keystrokes("cmd-2");
        let n = nodes(cx);
        assert!(
            has(
                &n,
                "Label",
                "DOCKER_HOST=unix:///tmp/hafen-app-test/docker.sock docker run -d --name hello -p 127.0.0.1:8080:80 nginx:alpine"
            ),
            "{n:?}"
        );
        assert!(has(&n, "Button", "Copy"), "{n:?}");
        cx.simulate_keystrokes("tab tab enter");
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
        assert!(copied.is_some_and(|t| t.starts_with("DOCKER_HOST=unix:///tmp/hafen-app-test/")));
    }

    #[hafen_ui::gpui::test]
    fn empty_list_without_a_known_docker_socket_shows_no_command(cx: &mut TestAppContext) {
        let mut snapshot = connected();
        snapshot.containers = Some(Vec::new());
        let (_view, cx) = open_with(snapshot, false, cx);
        cx.simulate_keystrokes("cmd-2");
        let n = nodes(cx);
        assert!(
            !n.iter().any(|(_, l, _)| l.contains("DOCKER_HOST")),
            "{n:?}"
        );
    }
}
