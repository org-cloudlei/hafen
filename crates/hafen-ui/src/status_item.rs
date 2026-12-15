//! The menu bar status item (PLAN.md 8.3, 10; issue #26).
//!
//! GPUI 0.3 has no API for `NSStatusItem`, so the item comes from the `tray-icon` crate (with its
//! menu crate `muda`); both run on the `AppKit` main thread that GPUI already drives, so no second
//! event loop is needed. Menu clicks arrive through a channel that the app awaits on GPUI's
//! foreground executor (no polling).
//!
//! The icon is a template image drawn in code ([`glyph`]): macOS tints it for light and dark menu
//! bars. A dimmed glyph means the engine is not running, as with system status items.

/// Hafen's status glyph, drawn in code as RGBA so no image asset is needed.
pub mod glyph {
    /// Engine state shown by the glyph.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Glyph {
        /// The engine runs: full glyph with the water line.
        Running,
        /// Starting or stopping: full glyph, no water line.
        Busy,
        /// Not running or not reachable: dimmed outline.
        Off,
    }

    /// Edge length of the bitmap in pixels (18 pt at 2x).
    pub const SIZE: u32 = 36;

    fn distance_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        let (abx, aby) = (b.0 - a.0, b.1 - a.1);
        let (apx, apy) = (p.0 - a.0, p.1 - a.1);
        let len2 = abx * abx + aby * aby;
        let t = if len2 == 0.0 {
            0.0
        } else {
            ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0)
        };
        let (dx, dy) = (apx - t * abx, apy - t * aby);
        (dx * dx + dy * dy).sqrt()
    }

    /// The glyph as straight RGBA (black, coverage in alpha), `SIZE` × `SIZE`.
    #[must_use]
    #[allow(clippy::cast_precision_loss, reason = "pixel coordinates below 64")]
    pub fn render(glyph: Glyph) -> Vec<u8> {
        // Basin: a U with rounded bottom corners, plus a mooring post in the middle.
        let mut segments: Vec<((f32, f32), (f32, f32))> = vec![
            ((6.0, 9.0), (6.0, 22.0)),
            ((30.0, 9.0), (30.0, 22.0)),
            ((12.0, 29.0), (24.0, 29.0)),
            ((18.0, 5.0), (18.0, 15.0)),
        ];
        // Rounded corners of the basin, approximated by short segments.
        for (cx, from, to) in [(12.0_f32, 180.0_f32, 90.0_f32), (24.0, 90.0, 0.0)] {
            let steps = 6;
            for i in 0..steps {
                let angle = |k: i32| {
                    let deg = from + (to - from) * (k as f32) / (steps as f32);
                    deg.to_radians()
                };
                let (a0, a1) = (angle(i), angle(i + 1));
                segments.push((
                    (cx + 6.0 * a0.cos(), 22.0 + 7.0 * a0.sin()),
                    (cx + 6.0 * a1.cos(), 22.0 + 7.0 * a1.sin()),
                ));
            }
        }
        if glyph == Glyph::Running {
            // The water line: two shallow waves.
            for i in 0..8 {
                let x0 = 11.0 + (i as f32) * 1.75;
                let x1 = x0 + 1.75;
                let wave = |x: f32| 21.0 + 1.4 * ((x - 11.0) / 14.0 * std::f32::consts::TAU).sin();
                segments.push(((x0, wave(x0)), (x1, wave(x1))));
            }
        }
        let half_width = 1.6;
        let alpha_scale = if glyph == Glyph::Off { 0.45 } else { 1.0 };
        let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                let d = segments
                    .iter()
                    .map(|&(a, b)| distance_to_segment(p, a, b))
                    .fold(f32::INFINITY, f32::min);
                // One pixel of anti-aliasing around the stroke.
                let coverage = (half_width + 0.5 - d).clamp(0.0, 1.0) * alpha_scale;
                let i = ((y * SIZE + x) * 4) as usize;
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "coverage is clamped to 0..=1"
                )]
                let alpha = (coverage * 255.0).round() as u8;
                rgba[i + 3] = alpha;
            }
        }
        rgba
    }
}

/// One entry of the status menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A clickable item; its `id` comes back on the channel.
    Action {
        id: String,
        label: String,
        enabled: bool,
    },
    /// Information only (shown disabled, as macOS does for status lines).
    Info(String),
    Separator,
}

#[cfg(target_os = "macos")]
pub use platform::*;

#[cfg(target_os = "macos")]
mod platform {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    use super::Entry;
    use super::glyph::{self, Glyph};

    /// Error creating the status item.
    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error("status item icon: {0}")]
        Icon(#[from] tray_icon::BadIcon),
        #[error("status item: {0}")]
        Tray(#[from] tray_icon::Error),
        #[error("status menu: {0}")]
        Menu(#[from] tray_icon::menu::Error),
    }

    /// The status item in the menu bar. Dropping it removes the item.
    pub struct StatusItem {
        tray: TrayIcon,
        glyph: Glyph,
        entries: Vec<Entry>,
    }

    impl std::fmt::Debug for StatusItem {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StatusItem")
                .field("glyph", &self.glyph)
                .field("entries", &self.entries)
                .finish_non_exhaustive()
        }
    }

    fn icon(g: Glyph) -> Result<Icon, Error> {
        Ok(Icon::from_rgba_with_scale(
            glyph::render(g),
            glyph::SIZE,
            glyph::SIZE,
            2.0,
        )?)
    }

    fn menu(entries: &[Entry]) -> Result<Menu, Error> {
        let menu = Menu::new();
        for entry in entries {
            match entry {
                Entry::Action { id, label, enabled } => {
                    menu.append(&MenuItem::with_id(id.as_str(), label, *enabled, None))?;
                }
                Entry::Info(label) => menu.append(&MenuItem::new(label, false, None))?,
                Entry::Separator => menu.append(&PredefinedMenuItem::separator())?,
            }
        }
        Ok(menu)
    }

    impl StatusItem {
        /// Adds the item to the menu bar. Must run on the main thread after the app launched
        /// (inside `Application::run`). Clicked action ids are sent to the returned receiver.
        pub fn new(
            tooltip: &str,
            g: Glyph,
            entries: Vec<Entry>,
        ) -> Result<(Self, async_channel::Receiver<String>), Error> {
            let (tx, rx) = async_channel::unbounded();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
                // The receiver lives as long as the app; a closed channel only means shutdown.
                tx.try_send(event.id.0).ok();
            })));
            let tray = TrayIconBuilder::new()
                .with_id("hafen")
                .with_tooltip(tooltip)
                .with_icon_templated(icon(g)?)
                .with_menu(Box::new(menu(&entries)?))
                .build()?;
            Ok((
                Self {
                    tray,
                    glyph: g,
                    entries,
                },
                rx,
            ))
        }

        /// Updates glyph, tooltip and menu; unchanged parts are not touched.
        pub fn update(
            &mut self,
            tooltip: &str,
            g: Glyph,
            entries: Vec<Entry>,
        ) -> Result<(), Error> {
            if g != self.glyph {
                self.tray.set_icon_templated(Some(icon(g)?))?;
                self.glyph = g;
            }
            if entries != self.entries {
                self.tray.set_menu(Some(Box::new(menu(&entries)?)));
                self.entries = entries;
            }
            self.tray.set_tooltip(Some(tooltip))?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::glyph::{Glyph, SIZE, render};

    fn coverage(g: Glyph) -> (usize, u8) {
        let rgba = render(g);
        assert_eq!(rgba.len(), (SIZE * SIZE * 4) as usize);
        let alphas: Vec<u8> = rgba.chunks(4).map(|px| px[3]).collect();
        let lit = alphas.iter().filter(|&&a| a > 0).count();
        (lit, alphas.into_iter().max().unwrap_or(0))
    }

    #[test]
    fn glyph_is_a_visible_template_image() {
        let (lit, max) = coverage(Glyph::Running);
        // A stroke glyph: clearly visible but far from a filled square.
        assert!(lit > 150 && lit < 700, "{lit} lit pixels");
        assert_eq!(max, 255);
        // Template images use only alpha: RGB stays black.
        assert!(
            render(Glyph::Running)
                .chunks(4)
                .all(|px| px[..3] == [0, 0, 0])
        );
    }

    #[test]
    fn off_glyph_is_dimmed_and_running_has_the_water_line() {
        let (running, _) = coverage(Glyph::Running);
        let (busy, busy_max) = coverage(Glyph::Busy);
        let (_, off_max) = coverage(Glyph::Off);
        assert!(running > busy, "water line adds pixels");
        assert_eq!(busy_max, 255);
        assert!(off_max < 128, "off is dimmed: {off_max}");
    }

    #[test]
    fn glyph_is_horizontally_symmetric_without_the_wave() {
        let rgba = render(Glyph::Busy);
        let alpha = |x: u32, y: u32| i16::from(rgba[((y * SIZE + x) * 4 + 3) as usize]);
        for y in 0..SIZE {
            for x in 0..SIZE / 2 {
                let diff = (alpha(x, y) - alpha(SIZE - 1 - x, y)).abs();
                assert!(diff <= 40, "asymmetric at ({x}, {y}): {diff}");
            }
        }
    }
}
