//! Hafen's own UI components and design tokens on top of GPUI (PLAN.md 7.4, 8.3).
//!
//! The app reaches GPUI only through this crate (`hafen_ui::gpui`), so a GPUI update is handled
//! in one place. GPUI is pinned to an exact version in the workspace manifest.

pub mod actions;
pub mod components;
pub mod icons;
pub mod log_view;
pub mod status_item;
pub mod terminal;
pub mod text_input;
pub mod theme;

pub use gpui;

/// Creates the GPUI application with the platform backend and Hafen's assets.
#[cfg(target_os = "macos")]
#[must_use]
pub fn application() -> gpui::Application {
    gpui_platform::application().with_assets(icons::Assets)
}
