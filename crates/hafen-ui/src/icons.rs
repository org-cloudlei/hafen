//! Hafen's icon set: small line icons on a 16 px grid, embedded in the binary (no asset files to
//! ship or load from disk). Drawn for Hafen; monochrome, tinted with the text color.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

/// An icon of the set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    /// Hafen's mark: a harbor basin with a quay.
    Harbor,
    /// The engine overview.
    Gauge,
    /// Containers.
    Container,
    /// The lab (prototype surfaces).
    Flask,
    /// Logs.
    Lines,
    /// Terminal.
    Prompt,
    /// Text input.
    Cursor,
    /// Controls.
    Sliders,
    /// Refresh.
    Refresh,
    /// Search.
    Search,
    /// Arrow down (follow the end of a log).
    ArrowDown,
    /// Start a container.
    Play,
    /// Stop a container.
    Stop,
}

impl Icon {
    /// The asset path of the icon.
    #[must_use]
    pub fn path(self) -> SharedString {
        SharedString::new_static(match self {
            Self::Harbor => "icons/harbor.svg",
            Self::Gauge => "icons/gauge.svg",
            Self::Container => "icons/container.svg",
            Self::Flask => "icons/flask.svg",
            Self::Lines => "icons/lines.svg",
            Self::Prompt => "icons/prompt.svg",
            Self::Cursor => "icons/cursor.svg",
            Self::Sliders => "icons/sliders.svg",
            Self::Refresh => "icons/refresh.svg",
            Self::Search => "icons/search.svg",
            Self::ArrowDown => "icons/arrow-down.svg",
            Self::Play => "icons/play.svg",
            Self::Stop => "icons/stop.svg",
        })
    }
}

const STROKE: &str = r#"fill="none" stroke="black" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round""#;

fn svg_for(path: &str) -> Option<String> {
    let body = match path {
        "icons/harbor.svg" => {
            r#"<path d="M2 4v6.5A3.5 3.5 0 0 0 5.5 14h5a3.5 3.5 0 0 0 3.5-3.5V4"/><path d="M5 9.5c1 .8 2 .8 3 0s2-.8 3 0"/><path d="M8 2v4.5"/>"#
        }
        "icons/gauge.svg" => {
            r#"<path d="M2.5 11.5a5.5 5.5 0 1 1 11 0"/><path d="M8 11.5 10.5 7"/><circle cx="8" cy="11.5" r=".75"/>"#
        }
        "icons/container.svg" => {
            r#"<rect x="2" y="4" width="12" height="9" rx="1.5"/><path d="M5 6.5v4M8 6.5v4M11 6.5v4"/><path d="M5.5 4V2.5h5V4"/>"#
        }
        "icons/flask.svg" => {
            r#"<path d="M6 2h4M6.5 2v4L3 12.5A1 1 0 0 0 3.9 14h8.2a1 1 0 0 0 .9-1.5L9.5 6V2"/><path d="M4.5 10h7"/>"#
        }
        "icons/lines.svg" => r#"<path d="M2.5 4h11M2.5 8h11M2.5 12h7"/>"#,
        "icons/prompt.svg" => {
            r#"<rect x="1.5" y="2.5" width="13" height="11" rx="1.5"/><path d="m4.5 6 2 2-2 2M8.5 10.5h3"/>"#
        }
        "icons/cursor.svg" => {
            r#"<path d="M6 2.5h4M6 13.5h4M8 2.5v11"/><rect x="1.5" y="5" width="13" height="6" rx="1.5" opacity=".5"/>"#
        }
        "icons/sliders.svg" => {
            r#"<path d="M2.5 4.5h11M2.5 11.5h11"/><circle cx="5.5" cy="4.5" r="1.5" fill="white"/><circle cx="10.5" cy="11.5" r="1.5" fill="white"/>"#
        }
        "icons/refresh.svg" => r#"<path d="M13 8a5 5 0 1 1-1.5-3.5"/><path d="M13 2.5V5h-2.5"/>"#,
        "icons/search.svg" => {
            r#"<circle cx="7" cy="7" r="4.25"/><path d="m10.25 10.25 3.25 3.25"/>"#
        }
        "icons/arrow-down.svg" => r#"<path d="M8 2.5v11M3.5 9 8 13.5 12.5 9"/>"#,
        "icons/play.svg" => {
            r#"<path d="M5 3.2v9.6a.5.5 0 0 0 .76.43l7.6-4.8a.5.5 0 0 0 0-.86l-7.6-4.8A.5.5 0 0 0 5 3.2Z"/>"#
        }
        "icons/stop.svg" => r#"<rect x="3.5" y="3.5" width="9" height="9" rx="1.5"/>"#,
        _ => return None,
    };
    Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" {STROKE}>{body}</svg>"#
    ))
}

/// The asset source with Hafen's icons; pass it to `Application::with_assets`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(svg_for(path).map(|svg| Cow::Owned(svg.into_bytes())))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(ALL
            .iter()
            .map(|icon| icon.path())
            .filter(|p| p.starts_with(path))
            .collect())
    }
}

const ALL: [Icon; 13] = [
    Icon::Harbor,
    Icon::Gauge,
    Icon::Container,
    Icon::Flask,
    Icon::Lines,
    Icon::Prompt,
    Icon::Cursor,
    Icon::Sliders,
    Icon::Refresh,
    Icon::Search,
    Icon::ArrowDown,
    Icon::Play,
    Icon::Stop,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_has_valid_svg() {
        for icon in ALL {
            let bytes = Assets
                .load(&icon.path())
                .expect("load")
                .expect("icon exists");
            let text = std::str::from_utf8(&bytes).expect("utf-8");
            assert!(
                text.starts_with("<svg") && text.ends_with("</svg>"),
                "{icon:?}"
            );
        }
        assert_eq!(Assets.list("icons/").expect("list").len(), ALL.len());
        assert!(Assets.load("icons/missing.svg").expect("load").is_none());
    }
}
