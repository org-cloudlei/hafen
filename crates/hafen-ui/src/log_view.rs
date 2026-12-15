//! A virtualized log view for very long logs (PLAN.md 8.3: 100,000 lines at ≥ 60 fps; #28).
//!
//! Only the visible rows are laid out and painted (`uniform_list`): the cost of a frame depends
//! on the window height, not on the number of lines. Filtering keeps a list of matching line
//! indices, so the full log is never copied. Keyboard: ↑/↓ move the current line, Page Up/Down,
//! Home/End jump, and the current line is the list's active descendant for `VoiceOver`.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, Hsla, ListSizingBehavior, Pixels, Point,
    Role, ScrollStrategy, SharedString, UniformListScrollHandle, Window, div, point, prelude::*,
    px, uniform_list,
};

use crate::actions::{
    SelectFirst, SelectLast, SelectNext, SelectPageDown, SelectPageUp, SelectPrevious,
};
use crate::theme::{Spacing, Theme, Type};

/// Severity of a log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
    /// A container's standard output (its log has no levels).
    Stdout,
    /// A container's standard error.
    Stderr,
}

impl Level {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Stdout => "OUT",
            Self::Stderr => "ERR",
        }
    }

    fn color(self, theme: &Theme) -> Hsla {
        let c = &theme.colors;
        match self {
            Self::Debug | Self::Stdout => c.text_faint,
            Self::Info => c.accent,
            Self::Warn => c.warning,
            Self::Error | Self::Stderr => c.danger,
        }
    }
}

/// One line of a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Time as shown ("12:04:31.207").
    pub time: SharedString,
    pub level: Level,
    pub text: SharedString,
}

/// Lines and the current filter: the pure part of the view, tested without a window.
#[derive(Clone, Debug, Default)]
pub struct LogModel {
    lines: Rc<Vec<Line>>,
    /// Indices into `lines` that match the filter; `None` while unfiltered.
    visible: Option<Vec<u32>>,
    filter: String,
}

impl LogModel {
    #[must_use]
    pub fn new(lines: Vec<Line>) -> Self {
        Self {
            lines: Rc::new(lines),
            visible: None,
            filter: String::new(),
        }
    }

    /// Number of lines shown (after filtering).
    #[must_use]
    pub fn len(&self) -> usize {
        self.visible.as_ref().map_or(self.lines.len(), Vec::len)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of lines in the log.
    #[must_use]
    pub fn total(&self) -> usize {
        self.lines.len()
    }

    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// The `row`-th shown line and its 1-based number in the whole log.
    #[must_use]
    pub fn row(&self, row: usize) -> Option<(usize, &Line)> {
        let index = match &self.visible {
            Some(visible) => *visible.get(row)? as usize,
            None => row,
        };
        self.lines.get(index).map(|line| (index + 1, line))
    }

    /// Appends `new` lines and drops the oldest beyond `capacity`; returns how many were dropped.
    pub fn append(&mut self, new: Vec<Line>, capacity: usize) -> usize {
        let needle = self.filter.trim().to_ascii_lowercase();
        let lines = Rc::make_mut(&mut self.lines);
        let start = lines.len();
        lines.extend(new);
        let dropped = lines.len().saturating_sub(capacity.max(1));
        if let Some(visible) = &mut self.visible {
            visible.extend(
                (start..lines.len())
                    .filter(|&i| matches_filter(&lines[i], &needle))
                    .map(|i| u32::try_from(i).unwrap_or(u32::MAX)),
            );
        }
        if dropped > 0 {
            lines.drain(..dropped);
            if let Some(visible) = &mut self.visible {
                let shift = u32::try_from(dropped).unwrap_or(u32::MAX);
                visible.retain(|&i| i >= shift);
                for i in visible.iter_mut() {
                    *i -= shift;
                }
            }
        }
        dropped
    }

    /// Removes every line (the filter stays).
    pub fn clear(&mut self) {
        self.lines = Rc::new(Vec::new());
        if self.visible.is_some() {
            self.visible = Some(Vec::new());
        }
    }

    /// Shows only lines whose text or level contains `filter` (ASCII case-insensitive).
    pub fn set_filter(&mut self, filter: &str) {
        filter.clone_into(&mut self.filter);
        let needle = filter.trim().to_ascii_lowercase();
        if needle.is_empty() {
            self.visible = None;
            return;
        }
        self.visible = Some(
            self.lines
                .iter()
                .enumerate()
                .filter(|(_, line)| matches_filter(line, &needle))
                .map(|(i, _)| u32::try_from(i).unwrap_or(u32::MAX))
                .collect(),
        );
    }
}

fn matches_filter(line: &Line, lowercase_needle: &str) -> bool {
    lowercase_needle.is_empty()
        || contains_ignore_ascii_case(&line.text, lowercase_needle)
        || line.level.label().eq_ignore_ascii_case(lowercase_needle)
}

fn contains_ignore_ascii_case(haystack: &str, lowercase_needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), lowercase_needle.as_bytes());
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// The log view.
pub struct LogView {
    label: SharedString,
    model: LogModel,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    /// The current line (keyboard cursor), a row index into the shown lines.
    cursor: usize,
}

impl std::fmt::Debug for LogView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogView")
            .field("label", &self.label)
            .field("lines", &self.model.total())
            .field("shown", &self.model.len())
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl Focusable for LogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LogView {
    pub fn new(
        label: impl Into<SharedString>,
        lines: Vec<Line>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self {
            label: label.into(),
            model: LogModel::new(lines),
            focus: cx.focus_handle().tab_stop(true),
            scroll: UniformListScrollHandle::new(),
            cursor: 0,
        }
    }

    #[must_use]
    pub fn model(&self) -> &LogModel {
        &self.model
    }

    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The scroll handle, e.g. for a scripted scroll benchmark.
    #[must_use]
    pub fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll
    }

    /// Scrolls so that the content offset is `y` pixels from the top.
    pub fn set_scroll_top(&self, y: Pixels) {
        self.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), -y));
    }

    /// The largest scroll offset (content height minus viewport height).
    #[must_use]
    pub fn max_scroll_top(&self) -> Pixels {
        let max: Point<Pixels> = self.scroll.0.borrow().base_handle.max_offset();
        max.y
    }

    pub fn set_filter(&mut self, filter: &str, cx: &mut Context<'_, Self>) {
        if filter == self.model.filter() {
            return;
        }
        self.model.set_filter(filter);
        self.cursor = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Appends lines, keeping at most `capacity`. If the current line was the last one (or the
    /// log was empty), it follows to the new last line, so a live log stays at its end.
    pub fn append(&mut self, lines: Vec<Line>, capacity: usize, cx: &mut Context<'_, Self>) {
        if lines.is_empty() {
            return;
        }
        let at_end = self.model.is_empty() || self.cursor + 1 >= self.model.len();
        let dropped = self.model.append(lines, capacity);
        let len = self.model.len();
        if len == 0 {
            self.cursor = 0;
        } else if at_end {
            self.cursor = len - 1;
            self.scroll
                .scroll_to_item(self.cursor, ScrollStrategy::Bottom);
        } else {
            self.cursor = self.cursor.saturating_sub(dropped).min(len - 1);
        }
        cx.notify();
    }

    /// Removes every line.
    pub fn clear(&mut self, cx: &mut Context<'_, Self>) {
        self.model.clear();
        self.cursor = 0;
        cx.notify();
    }

    /// Moves the current line to `row` and scrolls it into view.
    pub fn select(&mut self, row: usize, cx: &mut Context<'_, Self>) {
        let len = self.model.len();
        if len == 0 {
            return;
        }
        self.cursor = row.min(len - 1);
        self.scroll
            .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn page_rows(&self) -> usize {
        let state = self.scroll.0.borrow();
        let viewport = state.base_handle.bounds().size.height;
        let row = state
            .last_item_size
            .map_or(px(Type::DENSE_ROW), |size| size.item.height);
        if row <= px(0.) {
            return 1;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a positive number of rows in a window"
        )]
        let rows = (viewport / row).floor() as usize;
        rows.saturating_sub(1).max(1)
    }

    fn rows(&self, range: Range<usize>, theme: &Theme, focused: bool) -> Vec<gpui::AnyElement> {
        let c = &theme.colors;
        let total = self.model.len();
        let digits = self.model.total().max(1).to_string().len();
        range
            .filter_map(|row| {
                let (number, line) = self.model.row(row)?;
                let is_cursor = row == self.cursor;
                let label = SharedString::from(format!(
                    "Line {number}, {}, {}: {}",
                    line.time,
                    line.level.label(),
                    line.text
                ));
                Some(
                    div()
                        .id(("log-row", row))
                        .role(Role::ListItem)
                        .aria_label(label)
                        .aria_position_in_set(row + 1)
                        .aria_size_of_set(total)
                        .aria_selected(is_cursor)
                        .when(
                            is_cursor,
                            StatefulInteractiveElement::aria_active_descendant,
                        )
                        .h(px(Type::DENSE_ROW))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(Spacing::MD))
                        .px(px(Spacing::MD))
                        .when(is_cursor, |el| {
                            el.bg(if focused { c.selected } else { c.hover })
                        })
                        .child(
                            div()
                                .w(px(8. * f32::from(u8::try_from(digits).unwrap_or(u8::MAX))))
                                .flex_none()
                                .text_color(c.text_faint)
                                .child(SharedString::from(number.to_string())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(c.text_muted)
                                .child(line.time.clone()),
                        )
                        .child(
                            div()
                                .w(px(44.))
                                .flex_none()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(line.level.color(theme))
                                .child(line.level.label()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_color(c.terminal_foreground)
                                .child(line.text.clone()),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }
}

impl Render for LogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let c = theme.colors.clone();
        let focused = self.focus.is_focused(window);
        let keyboard_focus = focused && window.last_input_was_keyboard();
        let count = self.model.len();
        let view = cx.entity().downgrade();
        let label = SharedString::from(format!(
            "{}, {} of {} lines",
            self.label,
            count,
            self.model.total()
        ));
        div()
            .id("log-view")
            .role(Role::Log)
            .aria_label(label)
            .key_context("List")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| {
                this.select(this.cursor.saturating_sub(1), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select(this.cursor + 1, cx)))
            .on_action(cx.listener(|this, _: &SelectPageUp, _, cx| {
                let page = this.page_rows();
                this.select(this.cursor.saturating_sub(page), cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPageDown, _, cx| {
                let page = this.page_rows();
                this.select(this.cursor + page, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.select(0, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| {
                this.select(this.model.len().saturating_sub(1), cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(c.terminal_background)
            .border_1()
            .rounded(px(8.))
            .overflow_hidden()
            .border_color(if keyboard_focus {
                c.focus_ring
            } else {
                c.border
            })
            .font_family(theme.mono_font.clone())
            .text_size(px(Type::MONO))
            .when(count == 0, |el| {
                el.child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(c.text_muted)
                        .font_family(theme.ui_font.clone())
                        .child(format!("No lines match “{}”", self.model.filter())),
                )
            })
            .when(count > 0, |el| {
                el.child(
                    uniform_list("log-lines", count, move |range, window, cx| {
                        let theme = Theme::get(cx).clone();
                        view.upgrade().map_or_else(Vec::new, |view| {
                            let this = view.read(cx);
                            let focused = this.focus.is_focused(window);
                            this.rows(range, &theme, focused)
                        })
                    })
                    .with_sizing_behavior(ListSizingBehavior::Infer)
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .py(px(Spacing::XS)),
                )
            })
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.focus, cx);
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(level: Level, text: &str) -> Line {
        Line {
            time: "00:00:00.000".into(),
            level,
            text: SharedString::from(text.to_owned()),
        }
    }

    #[test]
    fn filter_keeps_line_numbers_of_the_whole_log() {
        let mut model = LogModel::new(vec![
            line(Level::Info, "GET /health 200"),
            line(Level::Error, "connection refused"),
            line(Level::Info, "GET /api 200"),
        ]);
        assert_eq!(model.len(), 3);
        model.set_filter("get");
        assert_eq!(model.len(), 2);
        assert_eq!(
            model.row(1).map(|(n, l)| (n, l.text.clone())),
            Some((3, "GET /api 200".into()))
        );
        model.set_filter("error");
        assert_eq!(model.len(), 1);
        assert_eq!(model.row(0).map(|(n, _)| n), Some(2));
        model.set_filter("  ");
        assert_eq!(model.len(), 3);
        assert!(model.row(3).is_none());
    }

    #[test]
    fn filter_handles_non_ascii_text() {
        let mut model = LogModel::new(vec![line(Level::Info, "Größe 日本語 ok")]);
        model.set_filter("日本");
        assert_eq!(model.len(), 1);
        model.set_filter("OK");
        assert_eq!(model.len(), 1);
        model.set_filter("missing");
        assert!(model.is_empty());
    }

    #[test]
    fn append_is_bounded_and_keeps_the_filter() {
        let mut model = LogModel::new(vec![line(Level::Stdout, "a1"), line(Level::Stderr, "b1")]);
        model.set_filter("a");
        assert_eq!(model.len(), 1);
        let dropped = model.append(
            vec![
                line(Level::Stdout, "a2"),
                line(Level::Stdout, "c"),
                line(Level::Stdout, "a3"),
            ],
            4,
        );
        assert_eq!(dropped, 1);
        assert_eq!(model.total(), 4);
        // "a1" fell out; the filter still shows the a-lines, numbered within the kept log.
        let shown: Vec<_> = (0..model.len())
            .filter_map(|r| model.row(r).map(|(n, l)| (n, l.text.to_string())))
            .collect();
        assert_eq!(shown, [(2, "a2".to_owned()), (4, "a3".to_owned())]);
        assert!(model.row(0).is_some_and(|(_, l)| l.level == Level::Stdout));
        model.clear();
        assert_eq!((model.total(), model.len()), (0, 0));
        model.set_filter("");
        model.append(vec![line(Level::Stderr, "x")], 4);
        assert_eq!(model.len(), 1);
    }
}
