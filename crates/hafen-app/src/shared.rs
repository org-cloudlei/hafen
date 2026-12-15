//! App-wide state: the daemon link and its latest snapshot, as a GPUI global that windows observe
//! and the menu bar item reads. It outlives the main window (closing the window keeps Hafen in
//! the menu bar).

use hafen_ui::gpui::{App, Global};

use crate::daemon::{Command, DaemonLink, Snapshot};

/// The daemon link and the latest snapshot.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) link: DaemonLink,
    pub(crate) snapshot: Snapshot,
    /// Whether the spike lab pages are shown (`--lab`, benchmarks, renders).
    pub(crate) lab: bool,
}

impl Global for Shared {}

impl Shared {
    #[must_use]
    pub(crate) fn get(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// Sends a command to the link thread.
    pub(crate) fn send(command: Command, cx: &App) {
        cx.global::<Self>().link.send(command);
    }
}
