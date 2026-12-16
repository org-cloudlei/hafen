//! Moby's volume events (`LogVolumeEvent`): the actor is the volume's name, the attributes say
//! which driver and, for `mount` and `unmount`, which container.
//!
//! | Action | When | Attributes |
//! |---|---|---|
//! | `create` | a volume that did not exist was created | `driver` |
//! | `mount` | a container that uses it starts | `driver`, `container`, `destination`, `read/write`, `propagation` |
//! | `unmount` | that container's run ended | `driver`, `container` |
//! | `destroy` | it was removed | `driver` |
//! | `prune` | `docker volume prune` (no actor) | `reclaimed` |

use std::collections::BTreeMap;

use hafen_core::events::{Event, EventType};

use super::Volumes;
use super::mounts::{LOCAL_DRIVER, MountPoint, MountType};
use super::runtime::{VolumeInfo, VolumeRuntime};

/// A volume event about `name`.
fn event(name: &str, action: &str, attributes: &[(&str, &str)]) -> Event {
    Event::now(
        EventType::Volume,
        action,
        name,
        attributes
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>(),
    )
}

/// The driver a mount point names (`local` if it names none).
fn driver(point: &MountPoint) -> &str {
    if point.driver.is_empty() {
        LOCAL_DRIVER
    } else {
        &point.driver
    }
}

/// `mount` for each volume of a starting container `id`, in the order of its mounts.
pub(crate) fn mounts(id: &str, points: &[MountPoint]) -> Vec<Event> {
    volume_points(points)
        .map(|point| {
            event(
                &point.name,
                "mount",
                &[
                    ("driver", driver(point)),
                    ("container", id),
                    ("destination", &point.destination),
                    ("read/write", if point.rw { "true" } else { "false" }),
                    ("propagation", &point.propagation),
                ],
            )
        })
        .collect()
}

/// `unmount` for each volume of container `id` whose run ended.
pub(crate) fn unmounts(id: &str, points: &[MountPoint]) -> Vec<Event> {
    volume_points(points)
        .map(|point| {
            event(
                &point.name,
                "unmount",
                &[("driver", driver(point)), ("container", id)],
            )
        })
        .collect()
}

fn volume_points(points: &[MountPoint]) -> impl Iterator<Item = &MountPoint> {
    points
        .iter()
        .filter(|point| point.kind == MountType::Volume && !point.name.is_empty())
}

impl<R: VolumeRuntime> Volumes<R> {
    /// Publishes `create` for a new volume.
    pub(super) fn created(&self, volume: &VolumeInfo) {
        self.events
            .publish(event(&volume.name, "create", &[("driver", &volume.driver)]));
    }

    /// Publishes `destroy` for a removed volume.
    pub(super) fn destroyed(&self, name: &str) {
        // Every volume Hafen keeps uses the local driver.
        self.events
            .publish(event(name, "destroy", &[("driver", LOCAL_DRIVER)]));
    }

    /// Publishes `prune` after `docker volume prune`.
    pub(super) fn pruned(&self, reclaimed: u64) {
        self.events
            .publish(event("", "prune", &[("reclaimed", &reclaimed.to_string())]));
    }

    /// Publishes `mount` for the volumes of container `id`, which starts now.
    pub(crate) fn mounted(&self, id: &str, points: &[MountPoint]) {
        for event in mounts(id, points) {
            self.events.publish(event);
        }
    }

    /// Publishes `unmount` for the volumes of container `id`, whose run ended.
    pub(crate) fn unmounted(&self, id: &str, points: &[MountPoint]) {
        for event in unmounts(id, points) {
            self.events.publish(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(name: &str, destination: &str, rw: bool) -> MountPoint {
        let mut point = MountPoint::anonymous(destination, "");
        point.name = name.to_owned();
        point.rw = rw;
        point
    }

    #[test]
    fn mount_events_carry_moby_attributes() {
        let mut bind = volume("", "/src", true);
        bind.kind = MountType::Bind;
        let events = mounts("c1", &[volume("data", "/data", false), bind]);
        assert_eq!(events.len(), 1, "binds have no volume events");
        let event = &events[0];
        assert_eq!(event.kind, EventType::Volume);
        assert_eq!(event.action, "mount");
        assert_eq!(event.actor_id, "data");
        let attributes: Vec<(&str, &str)> = event
            .attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            attributes,
            [
                ("container", "c1"),
                ("destination", "/data"),
                ("driver", "local"),
                ("propagation", ""),
                ("read/write", "false"),
            ]
        );
    }

    #[test]
    fn unmount_events_name_driver_and_container() {
        let events = unmounts("c1", &[volume("data", "/data", true)]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, "unmount");
        assert_eq!(events[0].attributes["driver"], "local");
        assert_eq!(events[0].attributes["container"], "c1");
        assert_eq!(events[0].attributes.len(), 2);
    }
}
