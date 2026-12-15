//! Hafen's basic components: buttons, badges, navigation list, tab bar, cards and key hints.
//!
//! Every interactive component is keyboard-operable (focusable, activated with Return/Space,
//! visible focus ring only for keyboard focus) and exposes a role and label to assistive
//! technology (`AccessKit` → `VoiceOver`).

use std::fmt;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ElementId, FocusHandle, FontWeight, Hsla, IntoElement, ParentElement,
    RenderOnce, Role, SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::*,
    px, svg,
};

use crate::actions::{Activate, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use crate::icons::Icon;
use crate::theme::{Radius, Spacing, Theme, Type};

/// A click or keyboard activation handler.
pub type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// A selection handler that receives the new index.
pub type SelectHandler = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// A toggle handler that receives the new state.
pub type ToggleHandler = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// An icon, tinted with `color`.
#[must_use]
pub fn icon(icon: Icon, size: f32, color: Hsla) -> impl IntoElement {
    svg()
        .path(icon.path())
        .size(px(size))
        .flex_none()
        .text_color(color)
}

/// Visual weight of a [`Button`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStyle {
    /// Filled with the accent color: the one main action of a view.
    Primary,
    /// Bordered: secondary actions.
    Secondary,
    /// Text only: toolbar actions.
    Ghost,
}

/// A push button.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<Icon>,
    style: ButtonStyle,
    disabled: bool,
    shortcut: Option<SharedString>,
    description: Option<SharedString>,
    on_press: Option<Handler>,
}

impl Button {
    #[must_use]
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            style: ButtonStyle::Secondary,
            disabled: false,
            shortcut: None,
            description: None,
            on_press: None,
        }
    }

    #[must_use]
    pub fn style(mut self, style: ButtonStyle) -> Self {
        self.style = style;
        self
    }

    #[must_use]
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// The keyboard shortcut announced to `VoiceOver`, e.g. "⌘R".
    #[must_use]
    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    #[must_use]
    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn on_press(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_press = Some(Rc::new(handler));
        self
    }
}

impl fmt::Debug for Button {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Button")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("style", &self.style)
            .field("disabled", &self.disabled)
            .finish_non_exhaustive()
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let (bg, fg, border) = match self.style {
            ButtonStyle::Primary => (c.accent, c.on_accent, c.accent),
            ButtonStyle::Secondary => (c.elevated, c.text, c.border),
            ButtonStyle::Ghost => (
                gpui::transparent_black(),
                c.text_muted,
                gpui::transparent_black(),
            ),
        };
        let hover_bg = match self.style {
            ButtonStyle::Primary => c.accent.opacity(0.88),
            _ => c.hover,
        };
        let enabled = !self.disabled;
        let press = self.on_press.clone();
        let activate = self.on_press;
        div()
            .id(self.id)
            .role(Role::Button)
            .aria_label(self.label.clone())
            .when_some(
                self.shortcut,
                gpui::StatefulInteractiveElement::aria_keyshortcuts,
            )
            .when_some(
                self.description,
                gpui::StatefulInteractiveElement::aria_description,
            )
            .key_context("Button")
            .when(enabled, |el| el.focusable().tab_stop(true))
            .h(px(28.))
            .px(px(Spacing::MD))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_size(px(Type::BODY))
            .font_weight(FontWeight::MEDIUM)
            .when(self.disabled, |el| el.opacity(0.45))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .active(|s| s.opacity(0.8))
            })
            .focus_visible(|s| s.border_color(c.focus_ring).border_2())
            .when_some(self.icon, |el, i| el.child(icon(i, 14., fg)))
            .child(self.label)
            .when_some(press.filter(|_| enabled), |el, handler| {
                el.on_click(move |_, window, cx| handler(window, cx))
            })
            .when_some(activate.filter(|_| enabled), |el, handler| {
                el.on_action(move |_: &Activate, window, cx| handler(window, cx))
            })
    }
}

/// A state color of a [`Badge`] or [`StatusDot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Success,
    Warning,
    Danger,
    Neutral,
    Accent,
}

impl Tone {
    #[must_use]
    pub fn color(self, theme: &Theme) -> Hsla {
        let c = &theme.colors;
        match self {
            Self::Success => c.success,
            Self::Warning => c.warning,
            Self::Danger => c.danger,
            Self::Neutral => c.neutral,
            Self::Accent => c.accent,
        }
    }
}

/// A small colored dot for a state.
#[must_use]
pub fn status_dot(tone: Tone, cx: &App) -> impl IntoElement {
    let color = tone.color(Theme::get(cx));
    div()
        .size(px(8.))
        .flex_none()
        .rounded_full()
        .when(!matches!(tone, Tone::Neutral), |el| el.bg(color))
        .border_2()
        .border_color(color)
}

/// A pill with a dot and a label ("Running", "Fixture data").
#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: Tone,
}

impl Badge {
    #[must_use]
    pub fn new(label: impl Into<SharedString>, tone: Tone) -> Self {
        Self {
            label: label.into(),
            tone,
        }
    }
}

impl fmt::Debug for Badge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Badge")
            .field("label", &self.label)
            .field("tone", &self.tone)
            .finish_non_exhaustive()
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let color = self.tone.color(theme);
        // GPUI exposes plain text children to assistive technology only through an element
        // with an id and a role, so the pill carries its own label.
        div()
            .id(ElementId::Name(format!("badge-{}", self.label).into()))
            .role(Role::Label)
            .aria_label(self.label.clone())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(20.))
            .px(px(8.))
            .rounded_full()
            .bg(color.opacity(0.12))
            .text_color(color)
            .text_size(px(Type::CAPTION))
            .font_weight(FontWeight::SEMIBOLD)
            .child(div().size(px(6.)).rounded_full().bg(color))
            .child(self.label)
    }
}

/// A key cap hint ("⌘K").
#[must_use]
pub fn key_hint(keys: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    let c = &Theme::get(cx).colors;
    div()
        .flex_none()
        .px(px(5.))
        .h(px(18.))
        .flex()
        .items_center()
        .rounded(px(Radius::SM))
        .border_1()
        .border_color(c.border)
        .text_size(px(Type::CAPTION))
        .text_color(c.text_faint)
        .child(keys.into())
}

/// A text paragraph that screen readers can reach (GPUI only exposes text with an id and a role).
pub fn label(id: impl Into<ElementId>, text: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    let text = text.into();
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(text.clone())
        .child(text)
}

struct FullValue(SharedString);

impl Render for FullValue {
    fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<'_, Self>) -> impl IntoElement {
        let c = &Theme::get(cx).colors;
        div()
            .max_w(px(520.))
            .px(px(Spacing::SM))
            .py(px(Spacing::XS))
            .bg(c.elevated)
            .border_1()
            .border_color(c.border)
            .rounded(px(Radius::MD))
            .shadow_sm()
            .text_size(px(Type::BODY))
            .text_color(c.text)
            .child(self.0.clone())
    }
}

/// Keep long values available at narrow widths without enlarging every row.
pub fn full_value(value: SharedString) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView {
    move |_, cx| cx.new(|_| FullValue(value.clone())).into()
}

/// A label and value row, read as "Label: value".
pub fn field(
    label: &str,
    value: impl Into<SharedString>,
    label_width: f32,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let c = &Theme::get(cx).colors;
    let value = value.into();
    div()
        .id(ElementId::Name(format!("field-{label}").into()))
        .role(Role::Label)
        .aria_label(SharedString::from(format!("{label}: {value}")))
        .when(value.len() > 24, |el| el.tooltip(full_value(value.clone())))
        .flex()
        .gap(px(Spacing::MD))
        .child(
            div()
                .w(px(label_width))
                .flex_none()
                .text_color(c.text_muted)
                .child(label.to_owned()),
        )
        .flex_none()
        .items_center()
        .py(px(Spacing::SM))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_ellipsis_middle()
                .child(value),
        )
}

/// A titled card on the elevated surface.
#[must_use]
pub fn card(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let c = &Theme::get(cx).colors;
    let title = title.into();
    div()
        .id(id)
        .role(Role::Group)
        .aria_label(title.clone())
        .flex()
        .flex_col()
        .gap(px(Spacing::SM))
        .p(px(Spacing::LG))
        .rounded(px(Radius::LG))
        .bg(c.elevated)
        .border_1()
        .border_color(c.border)
        .child(
            div()
                .text_size(px(Type::CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.text_muted)
                .child(title.to_uppercase()),
        )
}

/// One entry of a [`NavList`].
#[derive(Clone, Debug)]
pub struct NavItem {
    pub id: SharedString,
    pub label: SharedString,
    pub icon: Icon,
    /// Small trailing text (a count).
    pub detail: Option<SharedString>,
    /// Keyboard shortcut that selects the item ("⌘2"), announced by screen readers.
    pub shortcut: Option<SharedString>,
}

/// A group header inside a [`NavList`].
#[derive(Clone, Debug)]
pub struct NavSection {
    pub title: SharedString,
    pub items: Vec<NavItem>,
}

/// The sidebar navigation: a single tab stop (the list) whose selected row is its active
/// descendant, moved with ↑/↓/Home/End, as in `AppKit`'s source lists.
#[derive(IntoElement)]
pub struct NavList {
    id: ElementId,
    label: SharedString,
    focus: FocusHandle,
    sections: Vec<NavSection>,
    selected: usize,
    on_select: SelectHandler,
}

impl NavList {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        focus: &FocusHandle,
        sections: Vec<NavSection>,
        selected: usize,
        on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            focus: focus.clone(),
            sections,
            selected,
            on_select: Rc::new(on_select),
        }
    }
}

/// The index after moving `delta` within `len` items, clamped to the ends.
#[must_use]
pub fn step_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let max = len - 1;
    current.saturating_add_signed(delta).min(max)
}

impl fmt::Debug for NavList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavList")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl RenderOnce for NavList {
    #[allow(
        clippy::too_many_lines,
        reason = "one declarative element tree: list actions, sections, rows"
    )]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let total: usize = self.sections.iter().map(|s| s.items.len()).sum();
        let selected = self.selected.min(total.saturating_sub(1));
        let focused = self.focus.is_focused(window);
        let keyboard_focus = focused && window.last_input_was_keyboard();
        let on_select = self.on_select;

        let mut list = div()
            .id(self.id)
            .role(Role::ListBox)
            .aria_label(self.label)
            .key_context("List")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_action({
                let on_select = on_select.clone();
                move |_: &SelectPrevious, window, cx| {
                    on_select(step_index(selected, -1, total), window, cx);
                }
            })
            .on_action({
                let on_select = on_select.clone();
                move |_: &SelectNext, window, cx| {
                    on_select(step_index(selected, 1, total), window, cx);
                }
            })
            .on_action({
                let on_select = on_select.clone();
                move |_: &SelectFirst, window, cx| on_select(0, window, cx)
            })
            .on_action({
                let on_select = on_select.clone();
                move |_: &SelectLast, window, cx| on_select(total.saturating_sub(1), window, cx)
            });

        let mut index = 0;
        for section in self.sections {
            if !section.title.is_empty() {
                list = list.child(
                    div()
                        .px(px(Spacing::SM))
                        .pt(px(Spacing::MD))
                        .pb(px(Spacing::XS))
                        .text_size(px(Type::CAPTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c.text_faint)
                        .child(section.title),
                );
            }
            for item in section.items {
                let i = index;
                index += 1;
                let is_selected = i == selected;
                let on_select = on_select.clone();
                let fg = if is_selected { c.text } else { c.text_muted };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("nav-{}", item.id)))
                        .role(Role::ListBoxOption)
                        .aria_label(item.label.clone())
                        .when_some(
                            item.shortcut.clone(),
                            gpui::StatefulInteractiveElement::aria_keyshortcuts,
                        )
                        .aria_selected(is_selected)
                        .aria_position_in_set(i + 1)
                        .aria_size_of_set(total)
                        .when(
                            is_selected,
                            StatefulInteractiveElement::aria_active_descendant,
                        )
                        .h(px(32.))
                        .border_2()
                        .border_color(gpui::transparent_black())
                        .px(px(Spacing::SM))
                        .flex()
                        .items_center()
                        .gap(px(Spacing::SM))
                        .rounded(px(Radius::MD))
                        .cursor_pointer()
                        .text_size(px(Type::BODY))
                        .text_color(fg)
                        .when(is_selected, |el| {
                            el.bg(c.selected).font_weight(FontWeight::MEDIUM)
                        })
                        .when(!is_selected, |el| el.hover(|s| s.bg(c.hover)))
                        .active(|s| s.bg(c.selection))
                        .when(is_selected && keyboard_focus, |el| {
                            el.border_2().border_color(c.focus_ring)
                        })
                        .child(icon(item.icon, 16., c.accent))
                        .child(div().flex_1().child(item.label))
                        .when_some(item.detail, |el, detail| {
                            el.child(
                                div()
                                    .text_size(px(Type::CAPTION))
                                    .text_color(c.text_faint)
                                    .child(detail),
                            )
                        })
                        .on_click(move |_, window, cx| on_select(i, window, cx)),
                );
            }
        }
        list
    }
}

/// A horizontal tab bar: one tab stop, ←/→ switch tabs (selection follows focus).
#[derive(IntoElement)]
pub struct TabBar {
    id: ElementId,
    label: SharedString,
    focus: FocusHandle,
    tabs: Vec<(SharedString, Icon)>,
    selected: usize,
    on_select: SelectHandler,
    trailing: Option<AnyElement>,
}

impl TabBar {
    #[must_use]
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        focus: &FocusHandle,
        tabs: Vec<(SharedString, Icon)>,
        selected: usize,
        on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            focus: focus.clone(),
            tabs,
            selected,
            on_select: Rc::new(on_select),
            trailing: None,
        }
    }

    /// Content at the end of the bar (badges, actions).
    #[must_use]
    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }
}

impl fmt::Debug for TabBar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TabBar")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl RenderOnce for TabBar {
    #[allow(clippy::too_many_lines, reason = "one builder chain per tab bar")]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let len = self.tabs.len();
        let selected = self.selected.min(len.saturating_sub(1));
        let keyboard_focus = self.focus.is_focused(window) && window.last_input_was_keyboard();
        let on_select = self.on_select;
        let id = self.id.clone();
        div()
            .flex()
            .items_center()
            .h(px(40.))
            .px(px(Spacing::LG))
            .gap(px(Spacing::XS))
            .border_b_1()
            .border_color(c.border)
            .child(
                div()
                    .id(self.id)
                    .role(Role::TabList)
                    .aria_label(self.label)
                    .key_context("TabList")
                    .track_focus(&self.focus)
                    .flex()
                    .h_full()
                    .gap(px(Spacing::XS))
                    .on_action({
                        let on_select = on_select.clone();
                        move |_: &SelectPrevious, window, cx| {
                            on_select(step_index(selected, -1, len), window, cx);
                        }
                    })
                    .on_action({
                        let on_select = on_select.clone();
                        move |_: &SelectNext, window, cx| {
                            on_select(step_index(selected, 1, len), window, cx);
                        }
                    })
                    .on_action({
                        let on_select = on_select.clone();
                        move |_: &SelectFirst, window, cx| on_select(0, window, cx)
                    })
                    .on_action({
                        let on_select = on_select.clone();
                        move |_: &SelectLast, window, cx| {
                            on_select(len.saturating_sub(1), window, cx);
                        }
                    })
                    .children(
                        self.tabs
                            .into_iter()
                            .enumerate()
                            .map(|(i, (label, tab_icon))| {
                                let is_selected = i == selected;
                                let on_select = on_select.clone();
                                let fg = if is_selected { c.text } else { c.text_muted };
                                div()
                                    .id(ElementId::NamedInteger(
                                        SharedString::from(format!("{id}-tab")),
                                        i as u64,
                                    ))
                                    .role(Role::Tab)
                                    .aria_label(label.clone())
                                    .aria_selected(is_selected)
                                    .aria_position_in_set(i + 1)
                                    .aria_size_of_set(len)
                                    .when(
                                        is_selected,
                                        StatefulInteractiveElement::aria_active_descendant,
                                    )
                                    .h_full()
                                    .px(px(Spacing::SM))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .cursor_pointer()
                                    .text_size(px(Type::BODY))
                                    .text_color(fg)
                                    .border_b_2()
                                    .border_color(if is_selected {
                                        c.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .when(!is_selected, |el| el.hover(|s| s.text_color(c.text)))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(Radius::SM))
                                            .when(is_selected && keyboard_focus, |el| {
                                                el.border_2().border_color(c.focus_ring)
                                            })
                                            .child(icon(
                                                tab_icon,
                                                14.,
                                                if is_selected { c.accent } else { c.text_faint },
                                            ))
                                            .child(label),
                                    )
                                    .on_click(move |_, window, cx| on_select(i, window, cx))
                            }),
                    ),
            )
            .child(div().flex_1())
            .children(self.trailing)
    }
}

/// A labelled switch (role `Switch`, toggled with Return/Space or a click).
#[derive(IntoElement)]
pub struct Switch {
    id: ElementId,
    label: SharedString,
    on: bool,
    on_toggle: Option<ToggleHandler>,
}

impl Switch {
    #[must_use]
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            on,
            on_toggle: None,
        }
    }

    #[must_use]
    pub fn on_toggle(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(handler));
        self
    }
}

impl fmt::Debug for Switch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Switch")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("on", &self.on)
            .finish_non_exhaustive()
    }
}

impl RenderOnce for Switch {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let c = Theme::get(cx).colors.clone();
        let on = self.on;
        let toggle = self.on_toggle;
        div()
            .id(self.id)
            .role(Role::Switch)
            .aria_label(self.label.clone())
            .aria_toggled(if on {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .key_context("Button")
            .focusable()
            .tab_stop(true)
            .flex()
            .items_center()
            .gap(px(Spacing::SM))
            .cursor_pointer()
            .rounded(px(Radius::MD))
            .p(px(2.))
            .focus_visible(|s| s.border_2().border_color(c.focus_ring))
            .child(
                div()
                    .w(px(32.))
                    .h(px(18.))
                    .rounded_full()
                    .bg(if on { c.accent } else { c.border })
                    .p(px(2.))
                    .flex()
                    .when(on, gpui::Styled::justify_end)
                    .child(div().size(px(14.)).rounded_full().bg(gpui::white())),
            )
            .child(
                div()
                    .text_size(px(Type::BODY))
                    .text_color(c.text)
                    .child(self.label),
            )
            .when_some(toggle.clone(), |el, handler| {
                el.on_click(move |_, window, cx| handler(!on, window, cx))
            })
            .when_some(toggle, |el, handler| {
                el.on_action(move |_: &Activate, window, cx| handler(!on, window, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::step_index;

    #[test]
    fn step_index_clamps_at_both_ends() {
        assert_eq!(step_index(0, -1, 5), 0);
        assert_eq!(step_index(4, 1, 5), 4);
        assert_eq!(step_index(2, 1, 5), 3);
        assert_eq!(step_index(2, -10, 5), 0);
        assert_eq!(step_index(0, 1, 0), 0);
    }
}
