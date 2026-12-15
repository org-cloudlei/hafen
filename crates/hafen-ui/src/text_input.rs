//! A single-line text field with IME composition, the clipboard and the standard macOS editing
//! shortcuts (PLAN.md 8.3, issue #27).
//!
//! IME works through GPUI's `EntityInputHandler`: macOS's input method talks to the field through
//! `NSTextInputClient` (marked text, candidate window position from `bounds_for_range`). All
//! offsets the platform sends are UTF-16; the field stores UTF-8 and converts at the boundary.
//! The editing logic is in [`EditState`], which has no GPUI types and is unit-tested.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Role,
    ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill,
    point, prelude::*, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::actions::text::{
    Backspace, Copy, Cut, Delete, DeleteToLineStart, DeleteWordLeft, End, Home, Left, Paste, Right,
    SelectAll, SelectLeft, SelectRight, SelectToEnd, SelectToStart, SelectWordLeft,
    SelectWordRight, ShowCharacterPalette, Submit, WordLeft, WordRight,
};
use crate::icons::Icon;
use crate::theme::{Radius, Spacing, Theme, Type};

/// The editing state of a single line: text, selection and IME marked range (UTF-8 offsets).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditState {
    pub text: String,
    pub selected: Range<usize>,
    pub reversed: bool,
    pub marked: Option<Range<usize>>,
}

impl EditState {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let end = text.len();
        Self {
            text,
            selected: end..end,
            reversed: false,
            marked: None,
        }
    }

    /// The caret: the moving end of the selection.
    #[must_use]
    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selected.start
        } else {
            self.selected.end
        }
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = offset.min(self.text.len());
        self.selected = offset..offset;
        self.reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let offset = offset.min(self.text.len());
        if self.reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.reversed = !self.reversed;
            self.selected = self.selected.end..self.selected.start;
        }
    }

    #[must_use]
    pub fn previous_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(i, _)| (i < offset).then_some(i))
            .unwrap_or(0)
    }

    #[must_use]
    pub fn next_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find_map(|(i, _)| (i > offset).then_some(i))
            .unwrap_or(self.text.len())
    }

    /// Start of the word before `offset` (macOS ⌥←: skips separators, then the word).
    #[must_use]
    pub fn previous_word(&self, offset: usize) -> usize {
        self.text
            .unicode_word_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i < offset)
            .last()
            .unwrap_or(0)
    }

    /// End of the word after `offset` (macOS ⌥→).
    #[must_use]
    pub fn next_word(&self, offset: usize) -> usize {
        self.text
            .unicode_word_indices()
            .map(|(i, w)| i + w.len())
            .find(|&end| end > offset)
            .unwrap_or(self.text.len())
    }

    /// Replaces `range` (or the marked text, or the selection) with `new`, ending composition.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected.clone());
        let range = clamp_range(&range, self.text.len());
        self.text.replace_range(range.clone(), new);
        let caret = range.start + new.len();
        self.selected = caret..caret;
        self.reversed = false;
        self.marked = None;
    }

    /// Replaces like [`Self::replace`] but keeps `new` as IME marked text, with the selection
    /// `new_selected` relative to it (UTF-8).
    pub fn replace_and_mark(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        new_selected: Option<Range<usize>>,
    ) {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected.clone());
        let range = clamp_range(&range, self.text.len());
        self.text.replace_range(range.clone(), new);
        self.marked = (!new.is_empty()).then(|| range.start..range.start + new.len());
        self.selected = new_selected.map_or_else(
            || {
                let caret = range.start + new.len();
                caret..caret
            },
            |sel| range.start + sel.start.min(new.len())..range.start + sel.end.min(new.len()),
        );
        self.reversed = false;
    }

    /// Deletes the selection, or the grapheme before the caret.
    pub fn backspace(&mut self) -> bool {
        if self.selected.is_empty() {
            let previous = self.previous_boundary(self.cursor());
            if previous == self.cursor() {
                return false;
            }
            self.select_to(previous);
        }
        self.replace(None, "");
        true
    }

    /// Deletes the selection, or the grapheme after the caret.
    pub fn delete(&mut self) -> bool {
        if self.selected.is_empty() {
            let next = self.next_boundary(self.cursor());
            if next == self.cursor() {
                return false;
            }
            self.select_to(next);
        }
        self.replace(None, "");
        true
    }

    #[must_use]
    pub fn selected_text(&self) -> &str {
        &self.text[self.selected.clone()]
    }

    #[must_use]
    pub fn utf16_len(&self) -> usize {
        self.text.encode_utf16().count()
    }

    #[must_use]
    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.text.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    #[must_use]
    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.text.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    #[must_use]
    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    #[must_use]
    pub fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }
}

fn clamp_range(range: &Range<usize>, len: usize) -> Range<usize> {
    let start = range.start.min(len);
    start..range.end.clamp(start, len)
}

/// Events of a [`TextInput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The text changed (typing, paste, IME commit). Not sent for marked (uncommitted) text.
    Changed(String),
    /// Return was pressed.
    Submitted(String),
}

/// A single-line text field.
pub struct TextInput {
    focus: FocusHandle,
    state: EditState,
    label: SharedString,
    placeholder: SharedString,
    icon: Option<Icon>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    selecting: bool,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl std::fmt::Debug for TextInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextInput")
            .field("label", &self.label)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextInput {
    /// A field named `label` for assistive technology, showing `placeholder` while empty.
    pub fn new(
        label: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self {
            focus: cx.focus_handle().tab_stop(true),
            state: EditState::default(),
            label: label.into(),
            placeholder: placeholder.into(),
            icon: None,
            last_layout: None,
            last_bounds: None,
            selecting: false,
        }
    }

    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.state.text
    }

    #[must_use]
    pub fn state(&self) -> &EditState {
        &self.state
    }

    /// Replaces the whole text and moves the caret to its end.
    pub fn set_text(
        &mut self,
        text: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.state = EditState::new(text);
        self.changed(window, cx);
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        window.notify_text_input_changed(&self.focus);
        if self.state.marked.is_none() {
            cx.emit(TextInputEvent::Changed(self.state.text.clone()));
        }
        cx.notify();
    }

    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<'_, Self>) {
        let s = &mut self.state;
        let target = if s.selected.is_empty() {
            s.previous_boundary(s.cursor())
        } else {
            s.selected.start
        };
        s.move_to(target);
        self.selection_changed(window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<'_, Self>) {
        let s = &mut self.state;
        let target = if s.selected.is_empty() {
            s.next_boundary(s.cursor())
        } else {
            s.selected.end
        };
        s.move_to(target);
        self.selection_changed(window, cx);
    }

    fn word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<'_, Self>) {
        let target = self.state.previous_word(self.state.cursor());
        self.state.move_to(target);
        self.selection_changed(window, cx);
    }

    fn word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<'_, Self>) {
        let target = self.state.next_word(self.state.cursor());
        self.state.move_to(target);
        self.selection_changed(window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<'_, Self>) {
        let target = self.state.previous_boundary(self.state.cursor());
        self.state.select_to(target);
        self.selection_changed(window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<'_, Self>) {
        let target = self.state.next_boundary(self.state.cursor());
        self.state.select_to(target);
        self.selection_changed(window, cx);
    }

    fn select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let target = self.state.previous_word(self.state.cursor());
        self.state.select_to(target);
        self.selection_changed(window, cx);
    }

    fn select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let target = self.state.next_word(self.state.cursor());
        self.state.select_to(target);
        self.selection_changed(window, cx);
    }

    fn select_to_start(
        &mut self,
        _: &SelectToStart,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.state.select_to(0);
        self.selection_changed(window, cx);
    }

    fn select_to_end(&mut self, _: &SelectToEnd, window: &mut Window, cx: &mut Context<'_, Self>) {
        let end = self.state.text.len();
        self.state.select_to(end);
        self.selection_changed(window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.state.move_to(0);
        let end = self.state.text.len();
        self.state.select_to(end);
        self.selection_changed(window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.state.move_to(0);
        self.selection_changed(window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<'_, Self>) {
        let end = self.state.text.len();
        self.state.move_to(end);
        self.selection_changed(window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.state.backspace() {
            self.changed(window, cx);
        } else {
            window.play_system_bell();
        }
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.state.delete() {
            self.changed(window, cx);
        } else {
            window.play_system_bell();
        }
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.state.selected.is_empty() {
            let target = self.state.previous_word(self.state.cursor());
            self.state.select_to(target);
        }
        self.state.replace(None, "");
        self.changed(window, cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.state.selected.is_empty() {
            self.state.select_to(0);
        }
        self.state.replace(None, "");
        self.changed(window, cx);
    }

    #[allow(
        clippy::unused_self,
        reason = "action listeners are methods (cx.listener)"
    )]
    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<'_, Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            // A single line: line breaks become spaces, as in AppKit's single-line fields.
            let line = text.replace(['\r', '\n'], " ");
            self.state.replace(None, &line);
            self.changed(window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.state.selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.state.selected_text().to_owned(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.state.selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.state.selected_text().to_owned(),
            ));
            self.state.replace(None, "");
            self.changed(window, cx);
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<'_, Self>) {
        cx.emit(TextInputEvent::Submitted(self.state.text.clone()));
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.selecting = true;
        window.focus(&self.focus, cx);
        let index = self.index_for_position(event.position);
        if event.modifiers.shift {
            self.state.select_to(index);
        } else if event.click_count == 2 {
            let start = self.state.previous_word(index.saturating_add(1));
            let end = self.state.next_word(start);
            self.state.move_to(start);
            self.state.select_to(end);
        } else if event.click_count >= 3 {
            self.state.move_to(0);
            let end = self.state.text.len();
            self.state.select_to(end);
        } else {
            self.state.move_to(index);
        }
        self.selection_changed(window, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<'_, Self>) {
        self.selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.selecting {
            let index = self.index_for_position(event.position);
            self.state.select_to(index);
            self.selection_changed(window, cx);
        }
    }

    fn index_for_position(&self, position: Point<Pixels>) -> usize {
        if self.state.text.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.state.text.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<String> {
        let range = clamp_range(
            &self.state.range_from_utf16(&range_utf16),
            self.state.text.len(),
        );
        actual_range.replace(self.state.range_to_utf16(&range));
        Some(self.state.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.state.range_to_utf16(&self.state.selected),
            reversed: self.state.reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.state.selected = clamp_range(
            &self.state.range_from_utf16(&range_utf16),
            self.state.text.len(),
        );
        self.state.reversed = false;
        self.selection_changed(window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> Option<usize> {
        Some(self.state.utf16_len())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<'_, Self>) -> Option<Range<usize>> {
        self.state
            .marked
            .as_ref()
            .map(|r| self.state.range_to_utf16(r))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.state.marked = None;
        self.changed(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let range = range_utf16.map(|r| self.state.range_from_utf16(&r));
        self.state.replace(range, new_text);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let range = range_utf16.map(|r| self.state.range_from_utf16(&r));
        // The platform's selection is in UTF-16 relative to the new text: convert within it.
        let selected = new_selected_range_utf16.map(|sel| {
            let inserted = EditState::new(new_text);
            inserted.range_from_utf16(&sel)
        });
        self.state.replace_and_mark(range, new_text, selected);
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        if layout.text.as_ref() != self.state.text {
            return None;
        }
        let range = self.state.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<'_, Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&point)?;
        let layout = self.last_layout.as_ref()?;
        if layout.text.as_ref() != self.state.text {
            return None;
        }
        Some(
            self.state
                .offset_to_utf16(layout.closest_index_for_x(local.x)),
        )
    }
}

/// Paints the line, selection, IME underline and caret, and registers the input handler.
struct TextLine {
    input: Entity<TextInput>,
}

struct LinePrepaint {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for TextLine {
    type RequestLayoutState = ();
    type PrepaintState = LinePrepaint;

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
        style.size.height = window.line_height().into();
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
        let theme = Theme::get(cx);
        let input = self.input.read(cx);
        let state = &input.state;
        let style = window.text_style();
        let (display, color) = if state.text.is_empty() {
            (input.placeholder.clone(), theme.colors.text_faint)
        } else {
            (SharedString::from(state.text.clone()), style.color)
        };
        let run = TextRun {
            len: display.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match state.marked.as_ref() {
            Some(marked) if !state.text.is_empty() => [
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display.len() - marked.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect(),
            _ => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display, font_size, &runs, None);
        let (selection, cursor) = if state.selected.is_empty() {
            let x = if state.text.is_empty() {
                px(0.)
            } else {
                line.x_for_index(state.cursor())
            };
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + x, bounds.top()),
                        size(px(1.5), bounds.size.height),
                    ),
                    theme.colors.accent,
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(state.selected.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(state.selected.end),
                            bounds.bottom(),
                        ),
                    ),
                    theme.colors.selection,
                )),
                None,
            )
        };
        LinePrepaint {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.input.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let Some(line) = prepaint.line.take() else {
            return;
        };
        // Painting fails only when the glyph atlas is full; the next frame retries.
        line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        )
        .ok();
        if focus.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let focused = self.focus.is_focused(window);
        div()
            .id(ElementId::Name(
                format!("text-input-{}", self.focus_id_hint()).into(),
            ))
            .role(Role::TextInput)
            .aria_label(self.label.clone())
            .aria_value(SharedString::from(self.state.text.clone()))
            .aria_placeholder(self.placeholder.clone())
            .key_context("TextInput")
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_to_start))
            .on_action(cx.listener(Self::select_to_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .flex()
            .items_center()
            .gap(px(Spacing::SM))
            .h(px(30.))
            .px(px(Spacing::SM + 2.))
            .rounded(px(Radius::MD))
            .bg(c.elevated)
            .border_1()
            .border_color(if focused { c.focus_ring } else { c.border })
            .when(focused, gpui::Styled::shadow_xs)
            .text_size(px(Type::BODY))
            .line_height(px(18.))
            .text_color(c.text)
            .when_some(self.icon, |el, i| {
                el.child(crate::components::icon(i, 14., c.text_faint))
            })
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .child(TextLine { input: cx.entity() }),
            )
    }
}

impl TextInput {
    fn focus_id_hint(&self) -> String {
        // Stable per field: the label names the field for VoiceOver and is unique within a view.
        self.label.to_lowercase().replace(' ', "-")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_round_trip_with_emoji_and_cjk() {
        let s = EditState::new("e🙂漢");
        assert_eq!(s.utf16_len(), 4);
        assert_eq!(s.offset_from_utf16(1), 1);
        assert_eq!(s.offset_from_utf16(3), 5);
        assert_eq!(s.range_to_utf16(&(1..8)), 1..4);
    }

    #[test]
    fn ime_composition_marks_then_commits() {
        // Typing "nihon" with the Japanese IME: marked text grows, then the candidate commits.
        let mut s = EditState::new("");
        s.replace_and_mark(None, "に", None);
        assert_eq!(s.marked, Some(0..3));
        s.replace_and_mark(None, "にほ", None);
        assert_eq!(s.text, "にほ");
        assert_eq!(s.marked, Some(0..6));
        s.replace_and_mark(None, "にほん", Some(0..9));
        assert_eq!(s.selected, 0..9);
        s.replace(None, "日本");
        assert_eq!(s.text, "日本");
        assert_eq!(s.marked, None);
        assert_eq!(s.selected, 6..6);
    }

    #[test]
    fn composition_inside_existing_text() {
        let mut s = EditState::new("ab");
        s.move_to(1);
        s.replace_and_mark(None, "漢", None);
        assert_eq!(s.text, "a漢b");
        assert_eq!(s.marked, Some(1..4));
        s.replace_and_mark(None, "", None);
        assert_eq!(s.text, "ab");
        assert_eq!(s.marked, None);
        assert_eq!(s.selected, 1..1);
    }

    #[test]
    fn backspace_removes_whole_graphemes() {
        let mut s = EditState::new("a👍🏽");
        assert!(s.backspace());
        assert_eq!(s.text, "a");
        assert!(s.backspace());
        assert!(!s.backspace());
    }

    #[test]
    fn word_movement_matches_macos() {
        let s = EditState::new("docker run --rm alpine");
        assert_eq!(s.previous_word(22), 16);
        assert_eq!(s.previous_word(16), 13, "\"--\" is not a word");
        assert_eq!(s.next_word(0), 6);
        assert_eq!(s.next_word(6), 10);
        assert_eq!(s.next_word(22), 22);
    }

    #[test]
    fn selection_reverses_when_crossing_the_anchor() {
        let mut s = EditState::new("hello");
        s.move_to(3);
        s.select_to(1);
        assert_eq!(s.selected, 1..3);
        assert!(s.reversed);
        assert_eq!(s.cursor(), 1);
        s.select_to(5);
        assert_eq!(s.selected, 3..5);
        assert!(!s.reversed);
    }

    #[test]
    fn out_of_range_requests_are_clamped() {
        let mut s = EditState::new("abc");
        s.replace(Some(2..99), "Z");
        assert_eq!(s.text, "abZ");
    }
}
