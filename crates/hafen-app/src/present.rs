//! What the app says about the engine: headlines, state colors and the status menu, derived from
//! a [`Snapshot`]. Pure functions, so every state the UI can show is covered by tests.

use hafen_ui::components::Tone;
use hafen_ui::status_item::Entry;
use hafen_ui::status_item::glyph::Glyph;

use crate::daemon::{Container, Link, Snapshot, Vm};

/// The one-line summary of the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Headline {
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) tone: Tone,
}

/// How to start the daemon from a checkout (shown while it is not running).
pub(crate) const START_HINT: &str = "cargo xtask dev";

#[must_use]
pub(crate) fn headline(snapshot: &Snapshot) -> Headline {
    match (&snapshot.link, &snapshot.engine) {
        (Link::Disconnected { reason, retry_in }, _) => Headline {
            title: "Engine not reachable".to_owned(),
            detail: format!("{reason}. Retrying in {} s.", retry_in.as_secs()),
            tone: Tone::Neutral,
        },
        (Link::Connecting, _) => Headline {
            title: "Connecting to hafend…".to_owned(),
            detail: snapshot.socket.display().to_string(),
            tone: Tone::Neutral,
        },
        (Link::Connected, Some(engine)) => {
            let (title, tone) = match engine.vm {
                Vm::Running if engine.containerd_error.is_empty() => {
                    ("Engine running", Tone::Success)
                }
                Vm::Running => ("Engine degraded", Tone::Warning),
                Vm::Starting => ("Engine starting…", Tone::Warning),
                Vm::Stopping => ("Engine stopping…", Tone::Warning),
                Vm::Stopped => ("Engine stopped", Tone::Neutral),
                Vm::Failed => ("Engine failed", Tone::Danger),
                Vm::Disabled => ("Daemon running without VM", Tone::Neutral),
                Vm::Unknown => ("Daemon connected", Tone::Neutral),
            };
            let detail = if !engine.vm_error.is_empty() {
                engine.vm_error.clone()
            } else if !engine.containerd_error.is_empty() {
                format!("containerd: {}", engine.containerd_error)
            } else if let Some(error) = &snapshot.containers_error {
                format!("Couldn’t refresh containers: {error}")
            } else {
                containers_line(snapshot)
            };
            Headline {
                title: title.to_owned(),
                detail,
                tone,
            }
        }
        (Link::Connected, None) => Headline {
            title: "Connected".to_owned(),
            detail: String::new(),
            tone: Tone::Neutral,
        },
    }
}

/// "2 running · 5 containers", or why the list is missing.
#[must_use]
pub(crate) fn containers_line(snapshot: &Snapshot) -> String {
    match (&snapshot.containers, &snapshot.containers_error) {
        (Some(list), _) if list.is_empty() => "No containers".to_owned(),
        (Some(list), _) => format!(
            "{} running · {} container{}",
            snapshot.running(),
            list.len(),
            if list.len() == 1 { "" } else { "s" }
        ),
        (None, Some(error)) => format!("Container list unavailable: {error}"),
        (None, None) => "Container list not loaded yet".to_owned(),
    }
}

/// The color of a container state.
#[must_use]
pub(crate) fn container_tone(container: &Container) -> Tone {
    match container.state.as_str() {
        "running" => Tone::Success,
        "restarting" | "paused" | "created" => Tone::Warning,
        "dead" => Tone::Danger,
        _ => Tone::Neutral,
    }
}

/// The status item's glyph.
#[must_use]
pub(crate) fn glyph(snapshot: &Snapshot) -> Glyph {
    match (&snapshot.link, snapshot.engine.as_ref().map(|e| e.vm)) {
        (Link::Connected, Some(Vm::Running)) => Glyph::Running,
        (Link::Connected, Some(vm)) if vm.is_transitional() => Glyph::Busy,
        (Link::Connecting, _) => Glyph::Busy,
        _ => Glyph::Off,
    }
}

/// Most running containers listed in the status menu.
pub(crate) const MENU_CONTAINERS: usize = 6;

/// Tooltip, glyph and menu of the status item.
#[must_use]
pub(crate) fn status_menu(snapshot: &Snapshot) -> (String, Glyph, Vec<Entry>) {
    let head = headline(snapshot);
    let mut entries = vec![Entry::Info(format!("Hafen — {}", head.title))];
    if matches!(snapshot.link, Link::Connected) {
        entries.push(Entry::Info(containers_line(snapshot)));
        let running: Vec<&Container> = snapshot
            .containers
            .iter()
            .flatten()
            .filter(|c| c.is_running())
            .collect();
        if !running.is_empty() {
            entries.push(Entry::Separator);
            for c in running.iter().take(MENU_CONTAINERS) {
                entries.push(Entry::Action {
                    id: format!("container:{}", c.id),
                    label: format!("{}  —  {}", c.name, c.image),
                    enabled: true,
                });
            }
            if running.len() > MENU_CONTAINERS {
                entries.push(Entry::Info(format!(
                    "and {} more…",
                    running.len() - MENU_CONTAINERS
                )));
            }
        }
    } else {
        entries.push(Entry::Info(head.detail.clone()));
    }
    entries.push(Entry::Separator);
    entries.push(Entry::Action {
        id: "open".to_owned(),
        label: "Open Hafen".to_owned(),
        enabled: true,
    });
    let connected = matches!(snapshot.link, Link::Connected);
    entries.push(Entry::Action {
        id: if connected { "refresh" } else { "reconnect" }.to_owned(),
        label: if connected { "Refresh" } else { "Retry Now" }.to_owned(),
        enabled: true,
    });
    entries.push(Entry::Separator);
    entries.push(Entry::Action {
        id: "quit".to_owned(),
        label: "Quit Hafen".to_owned(),
        enabled: true,
    });
    let tooltip = format!("Hafen: {}", head.title);
    (tooltip, glyph(snapshot), entries)
}

/// A first `docker run` against this engine's Docker socket, ready to paste into a shell.
#[must_use]
pub(crate) fn docker_example(docker_socket: &std::path::Path) -> String {
    let path = docker_socket.display().to_string();
    // Quote only when the shell would split or expand the path.
    let host = if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@:,".contains(c))
    {
        format!("unix://{path}")
    } else {
        format!("'unix://{}'", path.replace('\'', r"'\''"))
    };
    format!("DOCKER_HOST={host} docker run -d --name hello -p 127.0.0.1:8080:80 nginx:alpine")
}

/// `100000` → `100,000`.
#[must_use]
pub(crate) fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::daemon::Engine;

    fn engine(vm: Vm) -> Engine {
        Engine {
            version: "0.0.0".into(),
            vm,
            vm_error: String::new(),
            containerd_version: "v2.4.3".into(),
            containerd_error: String::new(),
            data_disk: "Mounted".into(),
        }
    }

    fn container(name: &str, state: &str) -> Container {
        Container {
            id: format!("{name:0<64}"),
            name: name.into(),
            image: "nginx:alpine".into(),
            state: state.into(),
            status: "Up 2 minutes".into(),
            ports: vec!["0.0.0.0:8080->80/tcp".into()],
        }
    }

    fn snapshot(link: Link, vm: Option<Vm>, containers: Option<Vec<Container>>) -> Snapshot {
        Snapshot {
            socket: PathBuf::from("/tmp/h/hafend.sock"),
            link,
            engine: vm.map(engine),
            containers,
            containers_error: None,
            last_event: None,
            updated: None,
            docker_socket: None,
            busy: std::collections::BTreeMap::new(),
            action_error: None,
        }
    }

    #[test]
    fn disconnected_state_says_so_and_never_shows_containers() {
        let s = snapshot(
            Link::Disconnected {
                reason: "hafend is not running (no socket)".into(),
                retry_in: Duration::from_secs(4),
            },
            None,
            None,
        );
        let h = headline(&s);
        assert_eq!(h.title, "Engine not reachable");
        assert!(h.detail.contains("Retrying in 4 s"), "{}", h.detail);
        let (tooltip, g, entries) = status_menu(&s);
        assert_eq!(g, Glyph::Off);
        assert_eq!(tooltip, "Hafen: Engine not reachable");
        assert!(
            !entries
                .iter()
                .any(|e| matches!(e, Entry::Action { id, .. } if id.starts_with("container:")))
        );
        assert!(entries.contains(&Entry::Action {
            id: "reconnect".into(),
            label: "Retry Now".into(),
            enabled: true
        }));
    }

    #[test]
    fn running_engine_lists_running_containers_in_the_menu() {
        let s = snapshot(
            Link::Connected,
            Some(Vm::Running),
            Some(vec![container("web", "running"), container("db", "exited")]),
        );
        let h = headline(&s);
        assert_eq!(
            (h.title.as_str(), h.tone),
            ("Engine running", Tone::Success)
        );
        assert_eq!(h.detail, "1 running · 2 containers");
        let (_, g, entries) = status_menu(&s);
        assert_eq!(g, Glyph::Running);
        let listed: Vec<&str> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Action { id, label, .. } if id.starts_with("container:") => {
                    Some(label.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(listed, ["web  —  nginx:alpine"]);
    }

    #[test]
    fn menu_caps_the_container_list() {
        let many = (0..9)
            .map(|i| container(&format!("c{i}"), "running"))
            .collect();
        let (_, _, entries) =
            status_menu(&snapshot(Link::Connected, Some(Vm::Running), Some(many)));
        assert!(entries.contains(&Entry::Info("and 3 more…".into())));
    }

    #[test]
    fn vm_states_map_to_tones_and_glyphs() {
        let starting = snapshot(Link::Connected, Some(Vm::Starting), Some(vec![]));
        assert_eq!(headline(&starting).tone, Tone::Warning);
        assert_eq!(glyph(&starting), Glyph::Busy);
        let mut failed = snapshot(Link::Connected, Some(Vm::Failed), None);
        if let Some(e) = failed.engine.as_mut() {
            e.vm_error = "kernel not found".into();
        }
        let h = headline(&failed);
        assert_eq!(
            (h.tone, h.detail.as_str()),
            (Tone::Danger, "kernel not found")
        );
        assert_eq!(glyph(&failed), Glyph::Off);
        let no_vm = snapshot(Link::Connected, Some(Vm::Disabled), Some(vec![]));
        assert_eq!(headline(&no_vm).title, "Daemon running without VM");
        assert_eq!(headline(&no_vm).detail, "No containers");
    }

    #[test]
    fn container_states_have_colors() {
        assert_eq!(container_tone(&container("a", "running")), Tone::Success);
        assert_eq!(container_tone(&container("a", "exited")), Tone::Neutral);
        assert_eq!(container_tone(&container("a", "dead")), Tone::Danger);
        assert_eq!(container_tone(&container("a", "restarting")), Tone::Warning);
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(100_000), "100,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn docker_example_is_shell_safe() {
        assert_eq!(
            docker_example(std::path::Path::new("/Users/a/.hafen/run/docker.sock")),
            "DOCKER_HOST=unix:///Users/a/.hafen/run/docker.sock docker run -d --name hello -p 127.0.0.1:8080:80 nginx:alpine"
        );
        assert!(
            docker_example(std::path::Path::new("/tmp/my dir/it's.sock"))
                .starts_with("DOCKER_HOST='unix:///tmp/my dir/it'\\''s.sock' docker")
        );
    }
}
