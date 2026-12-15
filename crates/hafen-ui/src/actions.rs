//! Shared actions and the default keymap of Hafen's components.
//!
//! Key contexts keep bindings local: arrows move the selection in a focused list (`List`), switch
//! tabs in a focused tab bar (`TabList`), move the caret in a text field (`TextInput`) and go to the
//! shell in the terminal (`Terminal`). Tab and Shift-Tab move focus everywhere.

use gpui::{App, KeyBinding, actions};

actions!(
    hafen_ui,
    [
        /// Move focus to the next control (Tab).
        FocusNext,
        /// Move focus to the previous control (Shift-Tab).
        FocusPrevious,
        /// Activate the focused control (Return, Space).
        Activate,
        /// Move the selection up one item.
        SelectPrevious,
        /// Move the selection down one item.
        SelectNext,
        /// Move the selection up one page.
        SelectPageUp,
        /// Move the selection down one page.
        SelectPageDown,
        /// Select the first item.
        SelectFirst,
        /// Select the last item.
        SelectLast,
        /// Dismiss or clear (Escape).
        Cancel,
    ]
);

/// Text editing actions of [`crate::text_input::TextInput`].
pub mod text {
    use gpui::actions;

    actions!(
        hafen_text,
        [
            Backspace,
            Delete,
            DeleteWordLeft,
            DeleteToLineStart,
            Left,
            Right,
            WordLeft,
            WordRight,
            SelectLeft,
            SelectRight,
            SelectWordLeft,
            SelectWordRight,
            SelectAll,
            SelectToStart,
            SelectToEnd,
            Home,
            End,
            ShowCharacterPalette,
            Paste,
            Cut,
            Copy,
            Submit,
        ]
    );
}

/// Terminal actions of [`crate::terminal::TerminalView`].
pub mod terminal {
    use gpui::actions;

    actions!(
        hafen_terminal,
        [
            Copy,
            Paste,
            Clear,
            ScrollPageUp,
            ScrollPageDown,
            SendTab,
            SendBackTab,
            SendEscape
        ]
    );
}

/// Installs the default keymap. Call once at startup.
pub fn bind_keys(cx: &mut App) {
    use text as t;
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, None),
        KeyBinding::new("shift-tab", FocusPrevious, None),
        // Ctrl-Tab leaves controls that take Tab themselves (the terminal), as in AppKit.
        KeyBinding::new("ctrl-tab", FocusNext, None),
        KeyBinding::new("ctrl-shift-tab", FocusPrevious, None),
        KeyBinding::new("enter", Activate, Some("Button")),
        KeyBinding::new("space", Activate, Some("Button")),
        KeyBinding::new("up", SelectPrevious, Some("List")),
        KeyBinding::new("down", SelectNext, Some("List")),
        KeyBinding::new("pageup", SelectPageUp, Some("List")),
        KeyBinding::new("pagedown", SelectPageDown, Some("List")),
        KeyBinding::new("home", SelectFirst, Some("List")),
        KeyBinding::new("end", SelectLast, Some("List")),
        KeyBinding::new("cmd-up", SelectFirst, Some("List")),
        KeyBinding::new("cmd-down", SelectLast, Some("List")),
        KeyBinding::new("left", SelectPrevious, Some("TabList")),
        KeyBinding::new("right", SelectNext, Some("TabList")),
        KeyBinding::new("home", SelectFirst, Some("TabList")),
        KeyBinding::new("end", SelectLast, Some("TabList")),
        KeyBinding::new("escape", Cancel, None),
        // Text fields: the standard macOS editing shortcuts.
        KeyBinding::new("backspace", t::Backspace, Some("TextInput")),
        KeyBinding::new("delete", t::Delete, Some("TextInput")),
        KeyBinding::new("ctrl-d", t::Delete, Some("TextInput")),
        KeyBinding::new("alt-backspace", t::DeleteWordLeft, Some("TextInput")),
        KeyBinding::new("cmd-backspace", t::DeleteToLineStart, Some("TextInput")),
        KeyBinding::new("left", t::Left, Some("TextInput")),
        KeyBinding::new("right", t::Right, Some("TextInput")),
        KeyBinding::new("alt-left", t::WordLeft, Some("TextInput")),
        KeyBinding::new("alt-right", t::WordRight, Some("TextInput")),
        KeyBinding::new("shift-left", t::SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", t::SelectRight, Some("TextInput")),
        KeyBinding::new("alt-shift-left", t::SelectWordLeft, Some("TextInput")),
        KeyBinding::new("alt-shift-right", t::SelectWordRight, Some("TextInput")),
        KeyBinding::new("cmd-shift-left", t::SelectToStart, Some("TextInput")),
        KeyBinding::new("cmd-shift-right", t::SelectToEnd, Some("TextInput")),
        KeyBinding::new("cmd-a", t::SelectAll, Some("TextInput")),
        KeyBinding::new("cmd-v", t::Paste, Some("TextInput")),
        KeyBinding::new("cmd-c", t::Copy, Some("TextInput")),
        KeyBinding::new("cmd-x", t::Cut, Some("TextInput")),
        KeyBinding::new("home", t::Home, Some("TextInput")),
        KeyBinding::new("end", t::End, Some("TextInput")),
        KeyBinding::new("cmd-left", t::Home, Some("TextInput")),
        KeyBinding::new("cmd-right", t::End, Some("TextInput")),
        KeyBinding::new("ctrl-a", t::Home, Some("TextInput")),
        KeyBinding::new("ctrl-e", t::End, Some("TextInput")),
        KeyBinding::new("ctrl-cmd-space", t::ShowCharacterPalette, Some("TextInput")),
        KeyBinding::new("enter", t::Submit, Some("TextInput")),
        // Terminal: Cmd shortcuts stay with the app; everything else goes to the shell.
        KeyBinding::new("cmd-c", terminal::Copy, Some("Terminal")),
        KeyBinding::new("cmd-v", terminal::Paste, Some("Terminal")),
        KeyBinding::new("cmd-k", terminal::Clear, Some("Terminal")),
        KeyBinding::new("shift-pageup", terminal::ScrollPageUp, Some("Terminal")),
        KeyBinding::new("shift-pagedown", terminal::ScrollPageDown, Some("Terminal")),
        KeyBinding::new("tab", terminal::SendTab, Some("Terminal")),
        KeyBinding::new("shift-tab", terminal::SendBackTab, Some("Terminal")),
        KeyBinding::new("escape", terminal::SendEscape, Some("Terminal")),
    ]);
}
