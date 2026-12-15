//! The menu bar status item (PLAN.md 8.3, 10; issue #26).
//!
//! GPUI 0.3 has no API for `NSStatusItem`, so the item comes from the `tray-icon` crate (with its
//! menu crate `muda`); both run on the `AppKit` main thread that GPUI already drives, so no second
//! event loop is needed. Menu clicks arrive through a channel that the app awaits on GPUI's
//! foreground executor (no polling).
//!
//! The app embeds the two original menu bar PNGs from the brand kit as one 18 pt template.
//! `AppKit` chooses the resolution and tints the original mask for the current appearance.

/// The mark stays the same as the engine changes state. The tooltip and menu give the details.
pub mod glyph {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Glyph {
        Running,
        Busy,
        Off,
    }

    impl Glyph {
        #[must_use]
        pub const fn opacity(self) -> f64 {
            match self {
                Self::Running => 1.,
                Self::Busy => 0.75,
                Self::Off => 0.5,
            }
        }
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
    use objc2::rc::Retained;
    use objc2::{AnyThread as _, MainThreadMarker};
    use objc2_app_kit::{NSBitmapImageRep, NSCellImagePosition, NSImage, NSStatusBarButton};
    use objc2_foundation::{NSData, NSSize};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{TrayIcon, TrayIconBuilder};

    use super::Entry;
    use super::glyph::Glyph;

    /// Error creating the status item.
    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error("cannot decode the Hafen menu bar template at {0}x")]
        Template(usize),
        #[error("status button unavailable on the AppKit main thread")]
        NoButton,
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

    const TEMPLATES: [&[u8]; 2] = [
        include_bytes!("../../../design/app/HafenTemplate.png"),
        include_bytes!("../../../design/app/HafenTemplate@2x.png"),
    ];

    fn template_image() -> Result<Retained<NSImage>, Error> {
        let size = NSSize::new(18., 18.);
        let image = NSImage::initWithSize(NSImage::alloc(), size);
        for (i, png) in TEMPLATES.iter().enumerate() {
            let bitmap = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(png))
                .ok_or(Error::Template(i + 1))?;
            bitmap.setSize(size);
            image.addRepresentation(&bitmap);
        }
        image.setTemplate(true);
        Ok(image)
    }

    fn button(tray: &TrayIcon) -> Result<Retained<NSStatusBarButton>, Error> {
        let main = MainThreadMarker::new().ok_or(Error::NoButton)?;
        tray.ns_status_item()
            .and_then(|item| item.button(main))
            .ok_or(Error::NoButton)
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
            let menu = menu(&entries)?;
            Self::install(tooltip, g, entries, menu)
        }

        fn install(
            tooltip: &str,
            g: Glyph,
            entries: Vec<Entry>,
            menu: Menu,
        ) -> Result<(Self, async_channel::Receiver<String>), Error> {
            let (tx, rx) = async_channel::unbounded();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
                // The receiver lives as long as the app; a closed channel only means shutdown.
                tx.try_send(event.id.0).ok();
            })));
            let tray = TrayIconBuilder::new()
                .with_id("hafen")
                .with_tooltip(tooltip)
                .with_menu(Box::new(menu))
                .build()?;
            let button = button(&tray)?;
            let image = template_image()?;
            button.setImage(Some(&image));
            button.setImagePosition(NSCellImagePosition::ImageOnly);
            button.setAlphaValue(g.opacity());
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
                button(&self.tray)?.setAlphaValue(g.opacity());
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

    /// Exercise the template, tooltip and menu callback in the standalone `AppKit` example.
    /// The test uses only its own application, without screen access or synthetic input.
    #[cfg(all(feature = "render-snapshots", target_arch = "aarch64"))]
    pub fn check_native_menu() -> Result<(), Error> {
        use objc2_app_kit::NSApplication;

        let main = MainThreadMarker::new().ok_or(Error::NoButton)?;
        let app = NSApplication::sharedApplication(main);
        let entries = vec![
            Entry::Info("Engine running".into()),
            Entry::Separator,
            Entry::Action {
                id: "refresh".into(),
                label: "Refresh".into(),
                enabled: true,
            },
        ];
        let menu = menu(&entries)?;
        let (mut item, events) =
            StatusItem::install("Starting", Glyph::Busy, entries.clone(), menu.clone())?;
        assert!(item.tray.ns_status_item().expect("status item").isVisible());
        let button = button(&item.tray)?;
        let busy = button.alphaValue();
        item.update("Engine running", Glyph::Running, entries)?;
        assert!(button.alphaValue() > busy);
        assert_eq!(
            button.toolTip().expect("tooltip").to_string(),
            "Engine running"
        );
        let image = button.image().expect("installed status image");
        assert!(image.isTemplate());
        assert_eq!(image.representations().count(), 2);
        assert_eq!(image.size(), NSSize::new(18., 18.));

        // tray-icon attaches this NSMenu only while it is open. Get the same native object
        // through this process's main menu to invoke its action without a click.
        let previous = app.mainMenu();
        menu.init_for_nsapp();
        let native = app.mainMenu().expect("native menu");
        app.setMainMenu(previous.as_deref());
        assert_eq!(native.numberOfItems(), 3);
        assert!(!native.itemAtIndex(0).expect("status").isEnabled());
        assert!(native.itemAtIndex(1).expect("separator").isSeparatorItem());
        let action = native.itemAtIndex(2).expect("action");
        assert_eq!(action.title().to_string(), "Refresh");
        assert!(action.isEnabled());
        native.performActionForItemAtIndex(2);
        assert_eq!(events.try_recv().expect("menu callback"), "refresh");
        Ok(())
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    mod tests {
        use super::*;

        #[test]
        fn the_status_image_uses_both_original_resolutions_at_eighteen_points() {
            let image = template_image().expect("Hafen template");
            assert!(image.isTemplate());
            assert_eq!(image.size(), NSSize::new(18., 18.));
            let reps = image.representations();
            assert_eq!(reps.count(), 2);
            let mut dimensions = Vec::new();
            for index in 0..reps.count() {
                let rep = reps.objectAtIndex(index);
                assert_eq!(rep.size(), image.size());
                dimensions.push((rep.pixelsWide(), rep.pixelsHigh()));
            }
            dimensions.sort_unstable();
            assert_eq!(dimensions, [(18, 18), (36, 36)]);
        }

        #[test]
        fn the_template_remains_visible_in_every_state() {
            assert!(Glyph::Off.opacity() > 0.);
            assert!(Glyph::Off.opacity() < Glyph::Busy.opacity());
            assert!(Glyph::Busy.opacity() < Glyph::Running.opacity());
            assert!(Glyph::Running.opacity() <= 1.);
        }
    }
}
