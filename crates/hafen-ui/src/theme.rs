//! Design tokens: one Rust source for colors, spacing, radii and type (PLAN.md 7.4, 10).
//!
//! The palette is Hafen's own ("harbor"): deep sea blues, a teal accent and warm signal colors for
//! state. Every text/background pair used by the components meets WCAG AA (4.5:1 for body text);
//! `tests::contrast_meets_wcag_aa` checks it, so a token change cannot silently break contrast.
//!
//! The appearance follows the system (`WindowAppearance`); `Theme::for_appearance` picks the
//! light or dark variant and the app installs it as a GPUI global.

use gpui::{App, Global, Hsla, Pixels, Rgba, SharedString, WindowAppearance, px, rgb};

/// Light or dark, as the system reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Light,
    Dark,
}

impl Mode {
    /// The mode for a system appearance (vibrant variants count as their base mode).
    #[must_use]
    pub fn from_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::Light,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::Dark,
        }
    }
}

/// Colors of one mode. Names describe roles, not hues, so components never hard-code a color.
#[derive(Clone, Debug)]
pub struct Colors {
    /// Window background behind the content.
    pub background: Hsla,
    /// Sidebar and toolbar surfaces.
    pub surface: Hsla,
    /// Raised surfaces: cards, inputs, the log view.
    pub elevated: Hsla,
    /// Hovered rows and buttons.
    pub hover: Hsla,
    /// Selected row background.
    pub selected: Hsla,
    /// Hairlines between areas.
    pub border: Hsla,
    /// Main text.
    pub text: Hsla,
    /// Secondary text (labels, metadata).
    pub text_muted: Hsla,
    /// Tertiary text (placeholders, line numbers).
    pub text_faint: Hsla,
    /// Accent for primary actions, focus rings and the selection indicator.
    pub accent: Hsla,
    /// Text on an accent background.
    pub on_accent: Hsla,
    /// Text selection background.
    pub selection: Hsla,
    /// Focus ring around keyboard-focused controls.
    pub focus_ring: Hsla,
    /// Running / healthy.
    pub success: Hsla,
    /// Starting, stopping, degraded.
    pub warning: Hsla,
    /// Failed, errors.
    pub danger: Hsla,
    /// Neutral state (stopped, disabled).
    pub neutral: Hsla,
    /// Terminal and log background.
    pub terminal_background: Hsla,
    /// Terminal and log foreground.
    pub terminal_foreground: Hsla,
}

/// Spacing scale in pixels (4 px grid).
#[derive(Clone, Copy, Debug)]
pub struct Spacing;

impl Spacing {
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 12.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 24.0;
    pub const XXL: f32 = 32.0;
}

/// Corner radii.
#[derive(Clone, Copy, Debug)]
pub struct Radius;

impl Radius {
    pub const SM: f32 = 4.0;
    pub const MD: f32 = 6.0;
    pub const LG: f32 = 10.0;
}

/// Type scale (points) and font families. The UI uses the system font, as macOS apps do.
#[derive(Clone, Copy, Debug)]
pub struct Type;

impl Type {
    pub const UI_FAMILY: &'static str = ".SystemUIFont";
    pub const MONO_FAMILY: &'static str = "Menlo";
    pub const CAPTION: f32 = 11.0;
    pub const BODY: f32 = 13.0;
    pub const TITLE: f32 = 15.0;
    pub const HEADLINE: f32 = 22.0;
    pub const MONO: f32 = 12.0;
    /// Row height of the log view and other dense lists.
    pub const DENSE_ROW: f32 = 18.0;
    /// Row height of the sidebar and regular lists.
    pub const ROW: f32 = 28.0;
}

/// Durations of micro-interactions; all below 200 ms (PLAN.md 10).
#[derive(Clone, Copy, Debug)]
pub struct Motion;

impl Motion {
    pub const FAST_MS: u64 = 120;
    pub const BASE_MS: u64 = 180;
}

/// The active theme, installed as a GPUI global.
#[derive(Clone, Debug)]
pub struct Theme {
    pub mode: Mode,
    pub colors: Colors,
    pub ui_font: SharedString,
    pub mono_font: SharedString,
}

impl Global for Theme {}

/// A color from six hex digits ("0b6e78"). Tokens are literals, checked by the tests.
fn hex(digits: &str) -> Hsla {
    let value = u32::from_str_radix(digits, 16).expect("color tokens are six hex digits");
    rgb(value).into()
}

fn hex_alpha(digits: &str, alpha: f32) -> Hsla {
    let mut color = hex(digits);
    color.a = alpha;
    color
}

impl Theme {
    /// The theme for `mode`.
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        let colors = match mode {
            Mode::Light => Colors {
                background: hex("f7f8fa"),
                surface: hex("eef1f5"),
                elevated: hex("ffffff"),
                hover: hex_alpha("0b2540", 0.06),
                selected: hex_alpha("0e7c86", 0.14),
                border: hex("d9dee6"),
                text: hex("0f1b2a"),
                text_muted: hex("4a5668"),
                text_faint: hex("6b7585"),
                accent: hex("0b6e78"),
                on_accent: hex("ffffff"),
                selection: hex_alpha("0e7c86", 0.25),
                focus_ring: hex("0b6e78"),
                success: hex("1f7a3f"),
                warning: hex("9a5b00"),
                danger: hex("b3261e"),
                neutral: hex("5f6b7a"),
                terminal_background: hex("fbfcfd"),
                terminal_foreground: hex("1b2633"),
            },
            Mode::Dark => Colors {
                background: hex("0d141d"),
                surface: hex("111a25"),
                elevated: hex("16212e"),
                hover: hex_alpha("c8d6e8", 0.06),
                selected: hex_alpha("3fc1c9", 0.16),
                border: hex("223042"),
                text: hex("e6edf5"),
                text_muted: hex("a3b1c2"),
                text_faint: hex("8592a3"),
                accent: hex("3fc1c9"),
                on_accent: hex("06222a"),
                selection: hex_alpha("3fc1c9", 0.30),
                focus_ring: hex("5fd4db"),
                success: hex("4cc38a"),
                warning: hex("f0b45a"),
                danger: hex("ff7b72"),
                neutral: hex("8592a3"),
                terminal_background: hex("0a1018"),
                terminal_foreground: hex("dce4ee"),
            },
        };
        Self {
            mode,
            colors,
            ui_font: Type::UI_FAMILY.into(),
            mono_font: Type::MONO_FAMILY.into(),
        }
    }

    /// The theme matching a system appearance.
    #[must_use]
    pub fn for_appearance(appearance: WindowAppearance) -> Self {
        Self::new(Mode::from_appearance(appearance))
    }

    /// The installed theme. Panics if [`install`] was not called (a programming error).
    #[must_use]
    pub fn get(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// Installs (or replaces) the theme for `appearance`; returns whether the mode changed.
    pub fn install(appearance: WindowAppearance, cx: &mut App) -> bool {
        let mode = Mode::from_appearance(appearance);
        let changed = cx
            .try_global::<Self>()
            .is_none_or(|theme| theme.mode != mode);
        if changed {
            cx.set_global(Self::new(mode));
        }
        changed
    }
}

/// Converts a pixel token to GPUI pixels.
#[must_use]
pub fn space(value: f32) -> Pixels {
    px(value)
}

/// WCAG 2 relative luminance of an sRGB color.
#[must_use]
pub fn relative_luminance(color: Hsla) -> f32 {
    let rgba: Rgba = color.into();
    let channel = |c: f32| {
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
}

/// WCAG 2 contrast ratio of two opaque colors (1.0 to 21.0).
#[must_use]
pub fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_meets_wcag_aa() {
        for mode in [Mode::Light, Mode::Dark] {
            let c = Theme::new(mode).colors;
            let pairs = [
                ("text/background", c.text, c.background, 4.5),
                ("text/surface", c.text, c.surface, 4.5),
                ("text/elevated", c.text, c.elevated, 4.5),
                ("muted/background", c.text_muted, c.background, 4.5),
                ("muted/surface", c.text_muted, c.surface, 4.5),
                ("muted/elevated", c.text_muted, c.elevated, 4.5),
                ("faint/elevated", c.text_faint, c.elevated, 4.5),
                ("faint/terminal", c.text_faint, c.terminal_background, 4.5),
                ("on_accent/accent", c.on_accent, c.accent, 4.5),
                ("accent/background", c.accent, c.background, 4.5),
                ("success/elevated", c.success, c.elevated, 4.5),
                ("warning/elevated", c.warning, c.elevated, 4.5),
                ("danger/elevated", c.danger, c.elevated, 4.5),
                ("neutral/elevated", c.neutral, c.elevated, 4.5),
                (
                    "terminal",
                    c.terminal_foreground,
                    c.terminal_background,
                    7.0,
                ),
                // Non-text UI (focus ring) needs 3:1 (WCAG 1.4.11).
                ("focus/background", c.focus_ring, c.background, 3.0),
                ("focus/surface", c.focus_ring, c.surface, 3.0),
            ];
            for (name, fg, bg, min) in pairs {
                let ratio = contrast_ratio(fg, bg);
                assert!(ratio >= min, "{mode:?} {name}: {ratio:.2} < {min}");
            }
        }
    }

    #[test]
    fn appearance_maps_to_mode() {
        assert_eq!(
            Mode::from_appearance(WindowAppearance::VibrantDark),
            Mode::Dark
        );
        assert_eq!(Mode::from_appearance(WindowAppearance::Light), Mode::Light);
    }

    #[test]
    fn contrast_of_black_on_white_is_21() {
        let ratio = contrast_ratio(hex("000000"), hex("ffffff"));
        assert!((ratio - 21.0).abs() < 0.01, "{ratio}");
    }
}
