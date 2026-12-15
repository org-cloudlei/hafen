//! An embedded, interactive terminal (PLAN.md 8.3, issue #29).
//!
//! [`Session`] owns a PTY with a shell and Alacritty's terminal emulator (`alacritty_terminal`):
//! a reader thread parses the shell's output into the grid and wakes the view through a channel,
//! so an idle terminal costs no CPU. [`TerminalView`] paints the grid with GPUI, sends keys to the
//! shell, supports IME composition (marked text is drawn at the cursor), mouse selection with
//! copy/paste, scrollback and resizing.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use alacritty_terminal::event::{Event as TermEvent, EventListener, Notify, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Rgb};
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, FontStyle, FontWeight,
    GlobalElementId, Hsla, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Role, ScrollEvent, SharedString, Style, Task, TextRun,
    UTF16Selection, UnderlineStyle, Window, div, fill, point, prelude::*, px, relative, size,
};

use crate::actions::terminal::{
    Clear, Copy, Paste, ScrollPageDown, ScrollPageUp, SendBackTab, SendEscape, SendTab,
};
use crate::theme::{Mode, Theme, Type};

/// Forwards the emulator's events to the view (from the PTY reader thread).
#[derive(Clone)]
struct Listener(async_channel::Sender<TermEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        // Closed only while the view is being dropped.
        self.0.try_send(event).ok();
    }
}

/// Grid size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub columns: usize,
    pub lines: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// What to run in the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub working_directory: Option<PathBuf>,
}

impl Command {
    /// The user's login shell (`$SHELL`, else `/bin/zsh`) in their home directory.
    #[must_use]
    pub fn login_shell() -> Self {
        let program = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/zsh".to_owned());
        Self {
            program,
            args: vec!["-l".to_owned()],
            working_directory: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
}

/// Error starting a terminal session.
#[derive(Debug, thiserror::Error)]
#[error("could not start {program}: {source}")]
pub struct SpawnError {
    program: String,
    #[source]
    source: std::io::Error,
}

/// A shell in a PTY with its terminal state. GPUI-free, so it can be tested headless.
pub struct Session {
    term: Arc<FairMutex<Term<Listener>>>,
    notifier: Notifier,
    events: async_channel::Receiver<TermEvent>,
    size: GridSize,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Cell size used for the PTY's pixel size report (TIOCGWINSZ).
fn window_size(size: GridSize, cell: (u16, u16)) -> WindowSize {
    WindowSize {
        num_lines: u16::try_from(size.lines).unwrap_or(u16::MAX),
        num_cols: u16::try_from(size.columns).unwrap_or(u16::MAX),
        cell_width: cell.0,
        cell_height: cell.1,
    }
}

impl Session {
    /// Starts `command` in a new PTY of `size` cells.
    pub fn spawn(command: &Command, size: GridSize) -> Result<Self, SpawnError> {
        let (tx, events) = async_channel::unbounded();
        let listener = Listener(tx);
        let config = Config {
            scrolling_history: 10_000,
            ..Config::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let env = HashMap::from([
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
            ("TERM_PROGRAM".to_owned(), "Hafen".to_owned()),
        ]);
        let options = tty::Options {
            shell: Some(tty::Shell::new(
                command.program.clone(),
                command.args.clone(),
            )),
            working_directory: command.working_directory.clone(),
            drain_on_exit: true,
            env,
        };
        let error = |source| SpawnError {
            program: command.program.clone(),
            source,
        };
        let pty = tty::new(&options, window_size(size, (8, 16)), 0).map_err(error)?;
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false).map_err(error)?;
        let notifier = Notifier(event_loop.channel());
        event_loop.spawn();
        Ok(Self {
            term,
            notifier,
            events,
            size,
        })
    }

    /// Sends bytes to the shell.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.notifier.notify(bytes);
    }

    /// Resizes grid and PTY (the shell gets `SIGWINCH`).
    pub fn resize(&mut self, size: GridSize, cell: (u16, u16)) {
        if size == self.size || size.columns == 0 || size.lines == 0 {
            return;
        }
        self.size = size;
        self.term.lock().resize(size);
        self.notifier.on_resize(window_size(size, cell));
    }

    #[must_use]
    pub fn size(&self) -> GridSize {
        self.size
    }

    /// The visible screen as text, one line per row, trailing blanks trimmed.
    #[must_use]
    pub fn screen_text(&self) -> String {
        let term = self.term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset;
        let mut rows = vec![String::new(); self.size.lines];
        for cell in content.display_iter {
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let row = usize::try_from(cell.point.line.0 + i32::try_from(offset).unwrap_or(0));
            if let Some(text) = row.ok().and_then(|r| rows.get_mut(r)) {
                text.push(cell.c);
            }
        }
        rows.iter()
            .map(|r| r.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    }

    /// The emulator's event channel (wakeups, title, exit, clipboard requests).
    #[must_use]
    pub fn events(&self) -> &async_channel::Receiver<TermEvent> {
        &self.events
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Ends the reader thread; the PTY closes and the shell gets SIGHUP.
        self.notifier.0.send(Msg::Shutdown).ok();
    }
}

/// Bytes a key sends to the shell (xterm conventions), or `None` if the key produces text that
/// comes through the input method instead (letters, IME composition).
#[must_use]
pub fn key_bytes(keystroke: &gpui::Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let m = &keystroke.modifiers;
    if m.platform {
        return None; // ⌘ shortcuts belong to the app.
    }
    let key = keystroke.key.as_str();
    let cursor = |normal: &str, app: &str| -> Vec<u8> {
        let base = if app_cursor { app } else { normal };
        // Modified arrows: CSI 1;<mod> X (shift 2, alt 3, ctrl 5).
        let modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
        if modifier > 1 {
            let last = base.as_bytes()[base.len() - 1];
            let mut bytes = format!("\x1b[1;{modifier}").into_bytes();
            bytes.push(last);
            bytes
        } else {
            base.as_bytes().to_vec()
        }
    };
    let bytes = match key {
        "enter" => b"\r".to_vec(),
        "backspace" if m.alt => b"\x1b\x7f".to_vec(),
        "backspace" => b"\x7f".to_vec(),
        "up" => cursor("\x1b[A", "\x1bOA"),
        "down" => cursor("\x1b[B", "\x1bOB"),
        "right" => cursor("\x1b[C", "\x1bOC"),
        "left" => cursor("\x1b[D", "\x1bOD"),
        "home" => cursor("\x1b[H", "\x1bOH"),
        "end" => cursor("\x1b[F", "\x1bOF"),
        "pageup" => b"\x1b[5~".to_vec(),
        "pagedown" => b"\x1b[6~".to_vec(),
        "delete" => b"\x1b[3~".to_vec(),
        "insert" => b"\x1b[2~".to_vec(),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        "space" if m.control => vec![0],
        _ if m.control && key.len() == 1 => {
            let c = key.as_bytes()[0].to_ascii_lowercase();
            match c {
                b'a'..=b'z' => vec![c - b'a' + 1],
                b'[' => vec![0x1b],
                b'\\' => vec![0x1c],
                b']' => vec![0x1d],
                b'^' | b'6' => vec![0x1e],
                b'_' | b'-' => vec![0x1f],
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(bytes)
}

/// The 16 ANSI colors of a theme mode, tuned for contrast on the terminal background.
fn ansi_palette(mode: Mode) -> [u32; 16] {
    match mode {
        Mode::Dark => [
            0x001c_2633,
            0x00ff_7b72,
            0x004c_c38a,
            0x00f0_b45a,
            0x006c_b6ff,
            0x00d2_a8ff,
            0x003f_c1c9,
            0x00c9_d4e0,
            0x006e_7d8f,
            0x00ff_a198,
            0x007e_e2a8,
            0x00f8_cf7e,
            0x0096_d0ff,
            0x00e2_c5ff,
            0x007f_dbe0,
            0x00f5_f8fb,
        ],
        Mode::Light => [
            0x001b_2633,
            0x00b3_261e,
            0x001f_7a3f,
            0x008a_5300,
            0x001a_5fb4,
            0x007a_3e9d,
            0x000b_6e78,
            0x005f_6b7a,
            0x004a_5668,
            0x00c9_302c,
            0x0026_894a,
            0x009a_5b00,
            0x002a_6fd1,
            0x008b_4bb0,
            0x000d_7f8a,
            0x002b_3644,
        ],
    }
}

fn rgb_to_hsla(rgb: Rgb) -> Hsla {
    gpui::rgb((u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)).into()
}

/// The xterm 256-color palette entry `index` (16..=255).
#[must_use]
pub fn indexed_rgb(index: u8) -> Rgb {
    if index >= 232 {
        let v = 8 + 10 * (index - 232);
        return Rgb { r: v, g: v, b: v };
    }
    let i = index.saturating_sub(16);
    let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
    Rgb {
        r: level(i / 36),
        g: level((i / 6) % 6),
        b: level(i % 6),
    }
}

/// Resolves a cell color against the theme and the colors the program set (OSC 4/10/11).
fn resolve(
    color: AnsiColor,
    overrides: &alacritty_terminal::term::color::Colors,
    theme: &Theme,
) -> Hsla {
    let palette = ansi_palette(theme.mode);
    let index = match color {
        AnsiColor::Spec(rgb) => return rgb_to_hsla(rgb),
        AnsiColor::Indexed(i) => usize::from(i),
        AnsiColor::Named(named) => named as usize,
    };
    if let Some(rgb) = overrides[index] {
        return rgb_to_hsla(rgb);
    }
    match index {
        0..=15 => gpui::rgb(palette[index]).into(),
        16..=255 => rgb_to_hsla(indexed_rgb(u8::try_from(index).unwrap_or(255))),
        i if i == NamedColor::Background as usize => theme.colors.terminal_background,
        i if i == NamedColor::Cursor as usize => theme.colors.accent,
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            let base: Hsla = gpui::rgb(palette[i - NamedColor::DimBlack as usize]).into();
            base.opacity(0.7)
        }
        i if i == NamedColor::DimForeground as usize => {
            theme.colors.terminal_foreground.opacity(0.7)
        }
        _ => theme.colors.terminal_foreground,
    }
}

/// Events of a [`TerminalView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The program changed the title (OSC 0/2).
    Title(String),
    /// The shell exited.
    Exited,
}

/// The terminal view.
pub struct TerminalView {
    command: Command,
    session: Option<Session>,
    error: Option<String>,
    focus: FocusHandle,
    title: SharedString,
    /// IME composition shown at the cursor until committed.
    marked: Option<String>,
    cell: (Pixels, Pixels),
    origin: Point<Pixels>,
    selecting: bool,
    events_task: Option<Task<()>>,
}

impl std::fmt::Debug for TerminalView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalView")
            .field("command", &self.command)
            .field("running", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    /// A terminal running `command`; it starts on first layout (when its size is known).
    pub fn new(command: Command, cx: &mut Context<'_, Self>) -> Self {
        let title = SharedString::from(
            std::path::Path::new(&command.program)
                .file_name()
                .map_or_else(
                    || command.program.clone(),
                    |n| n.to_string_lossy().into_owned(),
                ),
        );
        Self {
            command,
            session: None,
            error: None,
            focus: cx.focus_handle().tab_stop(true),
            title,
            marked: None,
            cell: (px(7.), px(16.)),
            origin: Point::default(),
            selecting: false,
            events_task: None,
        }
    }

    #[must_use]
    pub fn title(&self) -> &SharedString {
        &self.title
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.session.is_some()
    }

    /// The visible screen as text (for tests and the accessibility value).
    #[must_use]
    pub fn screen_text(&self) -> String {
        self.session
            .as_ref()
            .map_or_else(String::new, Session::screen_text)
    }

    /// Starts (or restarts) the shell with `size` cells.
    pub fn start(&mut self, size: GridSize, cx: &mut Context<'_, Self>) {
        match Session::spawn(&self.command, size) {
            Ok(session) => {
                let events = session.events().clone();
                self.events_task = Some(cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        // Coalesce a burst of output into one redraw.
                        let mut batch = vec![event];
                        while let Ok(more) = events.try_recv() {
                            batch.push(more);
                        }
                        if this
                            .update(cx, |this, cx| this.handle_events(batch, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
                self.session = Some(session);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    fn handle_events(&mut self, events: Vec<TermEvent>, cx: &mut Context<'_, Self>) {
        for event in events {
            match event {
                TermEvent::Title(title) => {
                    self.title = title.clone().into();
                    cx.emit(TerminalEvent::Title(title));
                }
                TermEvent::ResetTitle => self.title = "shell".into(),
                TermEvent::ClipboardStore(_, text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                TermEvent::ClipboardLoad(_, format) => {
                    let text = cx
                        .read_from_clipboard()
                        .and_then(|i| i.text())
                        .unwrap_or_default();
                    self.write(format(&text).into_bytes());
                }
                TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
                TermEvent::ColorRequest(index, format) => {
                    let theme = Theme::get(cx).clone();
                    if let Some(session) = &self.session {
                        let color = {
                            let term = session.term.lock();
                            resolve(
                                AnsiColor::Indexed(u8::try_from(index).unwrap_or(0)),
                                term.colors(),
                                &theme,
                            )
                        };
                        let rgba: gpui::Rgba = color.into();
                        #[allow(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "color channels are 0..=1"
                        )]
                        let channel = |c: f32| (c * 255.0).round() as u8;
                        let reply = format(Rgb {
                            r: channel(rgba.r),
                            g: channel(rgba.g),
                            b: channel(rgba.b),
                        });
                        self.write(reply.into_bytes());
                    }
                }
                TermEvent::TextAreaSizeRequest(format) => {
                    if let Some(session) = &self.session {
                        let reply = format(window_size(session.size(), self.cell_u16()));
                        self.write(reply.into_bytes());
                    }
                }
                TermEvent::ChildExit(_) | TermEvent::Exit => {
                    self.session = None;
                    self.events_task = None;
                    cx.emit(TerminalEvent::Exited);
                }
                TermEvent::Wakeup
                | TermEvent::Bell
                | TermEvent::MouseCursorDirty
                | TermEvent::CursorBlinkingChange => {}
            }
        }
        cx.notify();
    }

    fn cell_u16(&self) -> (u16, u16) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "cell sizes are a few pixels"
        )]
        let to = |p: Pixels| f32::from(p).round() as u16;
        (to(self.cell.0), to(self.cell.1))
    }

    fn write(&self, bytes: Vec<u8>) {
        if let Some(session) = &self.session {
            session.write(bytes);
        }
    }

    fn scroll_to_bottom(&self) {
        if let Some(session) = &self.session {
            session.term.lock().scroll_display(Scroll::Bottom);
        }
    }

    fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let app_cursor = self
            .session
            .as_ref()
            .is_some_and(|s| s.term.lock().mode().contains(TermMode::APP_CURSOR));
        if self.session.is_none() {
            if event.keystroke.key == "enter" {
                let size = self.grid_size_for(window);
                self.start(size, cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.marked.is_some() {
            return; // The input method owns the keys while composing.
        }
        if let Some(bytes) = key_bytes(&event.keystroke, app_cursor) {
            self.scroll_to_bottom();
            if let Some(session) = &self.session {
                session.term.lock().selection = None;
            }
            self.write(bytes);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn grid_size_for(&self, window: &Window) -> GridSize {
        let viewport = window.viewport_size();
        grid_size(viewport.width, viewport.height, self.cell)
    }

    fn send(&mut self, bytes: &'static [u8], cx: &mut Context<'_, Self>) {
        self.scroll_to_bottom();
        self.write(bytes.to_vec());
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<'_, Self>) {
        let text = self
            .session
            .as_ref()
            .and_then(|s| s.term.lock().selection_to_string());
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let bracketed = self
            .session
            .as_ref()
            .is_some_and(|s| s.term.lock().mode().contains(TermMode::BRACKETED_PASTE));
        // Strip escape characters from pasted text so it cannot end bracketed paste early.
        let clean = text.replace('\x1b', "");
        let bytes = if bracketed {
            format!("\x1b[200~{clean}\x1b[201~")
        } else {
            clean.replace("\r\n", "\r").replace('\n', "\r")
        };
        self.scroll_to_bottom();
        self.write(bytes.into_bytes());
        cx.notify();
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<'_, Self>) {
        // ⌘K as in Terminal.app: clear the screen and scrollback, let the shell redraw its prompt.
        if let Some(session) = &self.session {
            let mut term = session.term.lock();
            term.grid_mut().clear_history();
        }
        self.send(b"\x0c", cx);
    }

    fn scroll_page(&mut self, scroll: Scroll, cx: &mut Context<'_, Self>) {
        if let Some(session) = &self.session {
            session.term.lock().scroll_display(scroll);
        }
        cx.notify();
    }

    fn grid_point(&self, position: Point<Pixels>) -> Option<(GridPoint, Side)> {
        let session = self.session.as_ref()?;
        let local = position - self.origin;
        let (cw, ch) = self.cell;
        let size = session.size();
        let col_f = (local.x / cw).max(0.);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to the grid below"
        )]
        let column = (col_f.floor() as usize).min(size.columns.saturating_sub(1));
        #[allow(clippy::cast_possible_truncation, reason = "rows of a window")]
        let row =
            ((local.y / ch).floor() as i32).clamp(0, i32::try_from(size.lines).unwrap_or(1) - 1);
        let half = if col_f.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let offset = i32::try_from(session.term.lock().grid().display_offset()).unwrap_or(0);
        Some((GridPoint::new(Line(row - offset), Column(column)), half))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus, cx);
        if let (Some((point, side)), Some(session)) =
            (self.grid_point(event.position), &self.session)
        {
            let ty = match event.click_count {
                2 => SelectionType::Semantic,
                3 => SelectionType::Lines,
                _ => SelectionType::Simple,
            };
            session.term.lock().selection = Some(Selection::new(ty, point, side));
            self.selecting = true;
            cx.notify();
        }
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.selecting {
            return;
        }
        if let (Some((point, side)), Some(session)) =
            (self.grid_point(event.position), &self.session)
        {
            if let Some(selection) = session.term.lock().selection.as_mut() {
                selection.update(point, side);
            }
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<'_, Self>) {
        self.selecting = false;
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<'_, Self>) {
        let delta = event.delta.pixel_delta(self.cell.1);
        #[allow(clippy::cast_possible_truncation, reason = "a few lines per event")]
        let lines = (delta.y / self.cell.1).round() as i32;
        if lines != 0
            && let Some(session) = &self.session
        {
            let mut term = session.term.lock();
            if !term.mode().contains(TermMode::ALT_SCREEN) {
                term.scroll_display(Scroll::Delta(lines));
                cx.notify();
            }
        }
    }
}

/// Grid size for a pixel area and cell size (at least 2×1).
#[must_use]
pub fn grid_size(width: Pixels, height: Pixels, cell: (Pixels, Pixels)) -> GridSize {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positive, window-sized"
    )]
    let count = |len: Pixels, unit: Pixels| (len / unit).floor().max(0.) as usize;
    GridSize {
        columns: count(width, cell.0).max(2),
        lines: count(height, cell.1).max(1),
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<UTF16Selection> {
        let len = self.marked.as_ref().map_or(0, |m| m.encode_utf16().count());
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn set_selected_text_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) {
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<'_, Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|m| 0..m.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.marked = None;
        if !text.is_empty() {
            self.scroll_to_bottom();
            self.write(text.as_bytes().to_vec());
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.marked = (!text.is_empty()).then(|| text.to_owned());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<Bounds<Pixels>> {
        // The IME candidate window goes below the cursor.
        let session = self.session.as_ref()?;
        let term = session.term.lock();
        let cursor = term.grid().cursor.point;
        let offset = i32::try_from(term.grid().display_offset()).unwrap_or(0);
        let (cw, ch) = self.cell;
        #[allow(clippy::cast_precision_loss, reason = "grid coordinates are small")]
        let origin = self.origin
            + point(
                cw * cursor.column.0 as f32,
                ch * (cursor.line.0 + offset) as f32,
            );
        Some(Bounds::new(origin, size(cw, ch)))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<usize> {
        None
    }
}

/// A styled run of cells in one row.
#[allow(clippy::struct_excessive_bools, reason = "cell attributes are flags")]
struct Run {
    column: usize,
    text: String,
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

/// Prepared paint data for one frame.
struct Frame {
    backgrounds: Vec<(usize, usize, usize, Hsla)>,
    rows: Vec<Vec<Run>>,
    selection: Vec<(usize, usize, usize)>,
    cursor: Option<(usize, usize, bool)>,
}

struct TerminalElement {
    view: Entity<TerminalView>,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Frame>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        #![allow(clippy::too_many_lines, reason = "one pass over the grid")]
        let theme = Theme::get(cx).clone();
        let font_size = px(Type::MONO + 1.);
        let font = Font {
            family: theme.mono_font.clone(),
            ..Font::default()
        };
        let font_id = window.text_system().resolve_font(&font);
        let cell_width = window
            .text_system()
            .advance(font_id, font_size, 'm')
            .map_or(px(7.5), |advance| advance.width);
        let cell = (cell_width, (font_size * 1.35).round());
        let size = grid_size(bounds.size.width, bounds.size.height, cell);
        let focused = self.view.read(cx).focus.is_focused(window);
        self.view.update(cx, |view, cx| {
            view.cell = cell;
            view.origin = bounds.origin;
            let cell_px = view.cell_u16();
            match view.session.as_mut() {
                Some(session) => session.resize(size, cell_px),
                None if view.error.is_none() && view.events_task.is_none() => view.start(size, cx),
                None => {}
            }
        });
        let view = self.view.read(cx);
        let session = view.session.as_ref()?;
        let term = session.term.lock();
        let content = term.renderable_content();
        let offset = i32::try_from(content.display_offset).unwrap_or(0);
        let mut frame = Frame {
            backgrounds: Vec::new(),
            rows: (0..size.lines).map(|_| Vec::new()).collect(),
            selection: Vec::new(),
            cursor: None,
        };
        let default_bg = theme.colors.terminal_background;
        let selection = content.selection;
        for indexed in content.display_iter {
            let Ok(row) = usize::try_from(indexed.point.line.0 + offset) else {
                continue;
            };
            if row >= size.lines {
                continue;
            }
            let cell = &indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let column = indexed.point.column.0;
            let (mut fg, mut bg) = (
                resolve(cell.fg, content.colors, &theme),
                resolve(cell.bg, content.colors, &theme),
            );
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = fg.opacity(0.7);
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            if bg != default_bg {
                match frame.backgrounds.last_mut() {
                    Some((r, start, len, color))
                        if *r == row && *start + *len == column && *color == bg =>
                    {
                        *len += width;
                    }
                    _ => frame.backgrounds.push((row, column, width, bg)),
                }
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                frame.selection.push((row, column, width));
            }
            let hidden = cell.flags.contains(Flags::HIDDEN);
            let ch = if hidden { ' ' } else { cell.c };
            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let underline = cell.flags.intersects(Flags::ALL_UNDERLINES);
            let strike = cell.flags.contains(Flags::STRIKEOUT);
            let runs = &mut frame.rows[row];
            match runs.last_mut() {
                Some(run)
                    if width == 1
                        && run.fg == fg
                        && run.bold == bold
                        && run.italic == italic
                        && run.underline == underline
                        && run.strike == strike
                        && run.column + run.text.chars().count() == column =>
                {
                    run.text.push(ch);
                }
                _ => runs.push(Run {
                    column,
                    text: ch.to_string(),
                    fg,
                    bold,
                    italic,
                    underline,
                    strike,
                }),
            }
            if width == 2 {
                // Start a new run after a wide character so the grid stays aligned.
                runs.push(Run {
                    column: column + 2,
                    text: String::new(),
                    fg,
                    bold,
                    italic,
                    underline,
                    strike,
                });
            }
        }
        if content.mode.contains(TermMode::SHOW_CURSOR) && content.display_offset == 0 {
            let p = content.cursor.point;
            if let Ok(row) = usize::try_from(p.line.0 + offset) {
                frame.cursor = Some((row, p.column.0, focused));
            }
        }
        Some(frame)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one pass over the grid: backgrounds, selection, glyph runs, cursor"
    )]
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut Self::RequestLayoutState,
        frame: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = Theme::get(cx).clone();
        let focus = self.view.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );
        let Some(frame) = frame.take() else {
            return;
        };
        let (cw, ch) = self.view.read(cx).cell;
        let origin = bounds.origin;
        #[allow(clippy::cast_precision_loss, reason = "grid coordinates are small")]
        let at = |row: usize, column: usize| origin + point(cw * column as f32, ch * row as f32);
        #[allow(clippy::cast_precision_loss, reason = "grid coordinates are small")]
        let cells = |n: usize| cw * n as f32;
        window.paint_quad(fill(bounds, theme.colors.terminal_background));
        for (row, column, len, color) in &frame.backgrounds {
            window.paint_quad(fill(
                Bounds::new(at(*row, *column), size(cells(*len), ch)),
                *color,
            ));
        }
        for (row, column, len) in &frame.selection {
            window.paint_quad(fill(
                Bounds::new(at(*row, *column), size(cells(*len), ch)),
                theme.colors.selection,
            ));
        }
        let font_size = px(Type::MONO + 1.);
        for (row, runs) in frame.rows.iter().enumerate() {
            for run in runs.iter().filter(|r| !r.text.trim().is_empty()) {
                let font = Font {
                    family: theme.mono_font.clone(),
                    weight: if run.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if run.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                    ..Font::default()
                };
                let text_run = TextRun {
                    len: run.text.len(),
                    font,
                    color: run.fg,
                    background_color: None,
                    underline: run.underline.then_some(UnderlineStyle {
                        color: Some(run.fg),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    strikethrough: run.strike.then_some(gpui::StrikethroughStyle {
                        color: Some(run.fg),
                        thickness: px(1.),
                    }),
                };
                let line = window.text_system().shape_line(
                    SharedString::from(run.text.clone()),
                    font_size,
                    &[text_run],
                    Some(cw),
                );
                line.paint(
                    at(row, run.column),
                    ch,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
            }
        }
        let marked = self.view.read(cx).marked.clone();
        if let Some((row, column, focused)) = frame.cursor {
            let rect = Bounds::new(at(row, column), size(cw, ch));
            if let Some(marked) = marked {
                // IME composition: underlined preedit text over the cursor cell.
                let run = TextRun {
                    len: marked.len(),
                    font: Font {
                        family: theme.mono_font.clone(),
                        ..Font::default()
                    },
                    color: theme.colors.terminal_foreground,
                    background_color: Some(theme.colors.terminal_background),
                    underline: Some(UnderlineStyle {
                        color: Some(theme.colors.accent),
                        thickness: px(1.5),
                        wavy: false,
                    }),
                    strikethrough: None,
                };
                let line = window
                    .text_system()
                    .shape_line(marked.into(), font_size, &[run], None);
                line.paint(rect.origin, ch, gpui::TextAlign::Left, None, window, cx)
                    .ok();
            } else if focused {
                window.paint_quad(fill(rect, theme.colors.accent.opacity(0.75)));
            } else {
                window.paint_quad(gpui::outline(
                    rect,
                    theme.colors.accent,
                    gpui::BorderStyle::Solid,
                ));
            }
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let c = theme.colors.clone();
        let keyboard_focus = self.focus.is_focused(window) && window.last_input_was_keyboard();
        let label = SharedString::from(format!("Terminal, {}", self.title));
        // The screen text is only computed when assistive technology is listening.
        let value = window
            .is_a11y_active()
            .then(|| SharedString::from(self.screen_text()));
        div()
            .id("terminal")
            .role(Role::Terminal)
            .aria_label(label)
            .aria_description("Ctrl-Tab moves focus out of the terminal")
            .when_some(value, gpui::StatefulInteractiveElement::aria_value)
            .key_context("Terminal")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::clear))
            .on_action(
                cx.listener(|this, _: &ScrollPageUp, _, cx| this.scroll_page(Scroll::PageUp, cx)),
            )
            .on_action(cx.listener(|this, _: &ScrollPageDown, _, cx| {
                this.scroll_page(Scroll::PageDown, cx);
            }))
            .on_action(cx.listener(|this, _: &SendTab, _, cx| this.send(b"\t", cx)))
            .on_action(cx.listener(|this, _: &SendBackTab, _, cx| this.send(b"\x1b[Z", cx)))
            .on_action(cx.listener(|this, _: &SendEscape, _, cx| this.send(b"\x1b", cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .cursor(gpui::CursorStyle::IBeam)
            .size_full()
            .p(px(10.))
            .bg(c.terminal_background)
            .rounded(px(8.))
            .border_1()
            .border_color(if keyboard_focus {
                c.focus_ring
            } else {
                c.border
            })
            .overflow_hidden()
            .child(TerminalElement { view: cx.entity() })
            .when(self.session.is_none() && self.events_task.is_none(), |el| {
                let message = self.error.clone().map_or_else(
                    || "Shell exited. Press Return to start a new one.".to_owned(),
                    |e| format!("{e}. Press Return to try again."),
                );
                el.child(
                    div()
                        .absolute()
                        .bottom(px(12.))
                        .left(px(12.))
                        .right(px(12.))
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(c.elevated)
                        .border_1()
                        .border_color(c.border)
                        .text_color(c.text_muted)
                        .text_size(px(Type::BODY))
                        .child(message),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::{Keystroke, Modifiers};

    use super::*;

    fn key(key: &str, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_owned(),
            key_char: None,
        }
    }

    #[test]
    fn keys_map_to_xterm_sequences() {
        let none = Modifiers::default();
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let cmd = Modifiers {
            platform: true,
            ..Modifiers::default()
        };
        assert_eq!(key_bytes(&key("enter", none), false), Some(b"\r".to_vec()));
        assert_eq!(key_bytes(&key("c", ctrl), false), Some(vec![3]));
        assert_eq!(key_bytes(&key("up", none), false), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(&key("up", none), true), Some(b"\x1bOA".to_vec()));
        assert_eq!(
            key_bytes(&key("right", shift), false),
            Some(b"\x1b[1;2C".to_vec())
        );
        assert_eq!(key_bytes(&key("c", cmd), false), None, "⌘C is the app's");
        assert_eq!(
            key_bytes(&key("a", none), false),
            None,
            "text goes through the IME"
        );
    }

    #[test]
    fn xterm_256_palette() {
        assert_eq!(indexed_rgb(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            indexed_rgb(231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(indexed_rgb(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(indexed_rgb(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            indexed_rgb(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
    }

    #[test]
    fn grid_size_fits_cells() {
        let size = grid_size(px(800.), px(400.), (px(8.), px(16.)));
        assert_eq!(
            size,
            GridSize {
                columns: 100,
                lines: 25
            }
        );
        let tiny = grid_size(px(1.), px(1.), (px(8.), px(16.)));
        assert_eq!(
            tiny,
            GridSize {
                columns: 2,
                lines: 1
            }
        );
    }

    /// A real PTY round trip: the shell's output lands in the emulator's grid.
    #[test]
    fn session_runs_a_program_in_a_pty() {
        let command = Command {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "printf 'hafen %s\\n' pty-ok; stty size".to_owned(),
            ],
            working_directory: None,
        };
        let session = Session::spawn(
            &command,
            GridSize {
                columns: 40,
                lines: 6,
            },
        )
        .expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = session.screen_text();
            if text.contains("hafen pty-ok") && text.contains("6 40") {
                break;
            }
            assert!(Instant::now() < deadline, "no output in time: {text:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn session_takes_input() {
        let command = Command {
            program: "/bin/cat".to_owned(),
            args: Vec::new(),
            working_directory: None,
        };
        let session = Session::spawn(
            &command,
            GridSize {
                columns: 40,
                lines: 4,
            },
        )
        .expect("spawn");
        session.write(b"echo-\xe6\x97\xa5\xe6\x9c\xac\r".to_vec());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.screen_text().contains("echo-日本") {
            assert!(Instant::now() < deadline, "{:?}", session.screen_text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
