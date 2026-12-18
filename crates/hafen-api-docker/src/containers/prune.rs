//! `POST /containers/prune` (`docker container prune`), as Moby's `ContainersPrune`: removes
//! every container that is not running (nor paused or restarting) and matches the `until`
//! and `label` filters, then publishes `prune` with the space reclaimed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use hafen_core::events::{Event, EventType};
use serde_json::{Value, json};

use super::{Container, Containers, Error};
use crate::containers::runtime::ContainerRuntime;
use crate::images::list::{UnixNanos, nanos_of, timestamp};
use crate::networks::driver::NetworkDriver;
use crate::query::Filters;

/// The filters Moby accepts (`containersAcceptedFilters`).
const ACCEPTED: &[&str] = &["label", "label!", "until"];

/// What prune selects, read from its filters.
#[derive(Debug, Default)]
struct Selection {
    /// Only containers created before this.
    until: Option<UnixNanos>,
    label: Vec<String>,
    not_label: Vec<String>,
}

impl Selection {
    fn new(filters: &Filters, now: SystemTime) -> Result<Self, Error> {
        if let Some(key) = filters.unknown_key(ACCEPTED) {
            return Err(Error::InvalidParameter(format!("invalid filter '{key}'")));
        }
        let until = match filters.values("until") {
            [] => None,
            [value] => Some(
                timestamp(value, nanos_of(now))
                    .map_err(|error| Error::InvalidParameter(error.to_string()))?,
            ),
            _ => {
                return Err(Error::InvalidParameter(
                    "more than one until filter specified".to_owned(),
                ));
            }
        };
        Ok(Self {
            until,
            label: filters.values("label").to_vec(),
            not_label: filters.values("label!").to_vec(),
        })
    }

    /// Moby's check for one container that is not running.
    fn matches(&self, created: SystemTime, labels: &BTreeMap<String, String>) -> bool {
        self.until.is_none_or(|until| nanos_of(created) <= until)
            && self.label.iter().all(|f| label_matches(f, labels))
            // `MatchKVList("label!")`: left out only if every `label!` filter matches.
            && (self.not_label.is_empty()
                || !self.not_label.iter().all(|f| label_matches(f, labels)))
    }
}

/// One `key` or `key=value` filter of Moby's `MatchKVList`.
fn label_matches(filter: &str, labels: &BTreeMap<String, String>) -> bool {
    match filter.split_once('=') {
        Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
        None => labels.contains_key(filter),
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// `POST /containers/prune`: `{"ContainersDeleted": [...] | null, "SpaceReclaimed": n}`.
    pub async fn prune(&self, filters: &Filters) -> Result<Value, Error> {
        let selection = Selection::new(filters, SystemTime::now())?;
        let candidates: Vec<Arc<Container>> = self
            .all()
            .into_iter()
            .filter(|container| {
                let state = container.state();
                !state.removed
                    && !state.active()
                    && selection.matches(container.record.created, &container.record.config.labels)
            })
            .collect();
        let mut deleted = Vec::new();
        let mut reclaimed: u64 = 0;
        for container in candidates {
            let id = container.id().to_owned();
            let size = match self.runtime.layer_size(&id).await {
                Ok(size) => size.map_or(0, |size| size.rw),
                Err(error) => {
                    tracing::debug!(container = %id, %error, "cannot measure the container");
                    0
                }
            };
            // A container that started or went away meanwhile is left out, as in Moby.
            if let Err(error) = self.remove(&id, false, false).await {
                tracing::warn!(container = %id, %error, "failed to prune the container");
                continue;
            }
            reclaimed = reclaimed.saturating_add(u64::try_from(size).unwrap_or(0));
            deleted.push(id);
        }
        self.events.publish(Event::now(
            EventType::Container,
            "prune",
            "",
            BTreeMap::from([("reclaimed".to_owned(), reclaimed.to_string())]),
        ));
        let deleted = if deleted.is_empty() {
            Value::Null
        } else {
            json!(deleted)
        };
        Ok(json!({"ContainersDeleted": deleted, "SpaceReclaimed": reclaimed}))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::query::Query;

    fn filters(query: &str) -> Filters {
        Query::parse(Some(query)).filters().unwrap()
    }

    #[test]
    fn only_moby_s_filters_are_accepted() {
        let now = SystemTime::now();
        let error = Selection::new(
            &filters("filters=%7B%22status%22%3A%5B%22exited%22%5D%7D"),
            now,
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::InvalidParameter("invalid filter 'status'".into())
        );
        let error = Selection::new(
            &filters("filters=%7B%22until%22%3A%5B%221h%22%2C%222h%22%5D%7D"),
            now,
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::InvalidParameter("more than one until filter specified".into())
        );
    }

    #[test]
    fn until_and_labels_select() {
        let now = SystemTime::now();
        let selection = Selection::new(
            &filters(
                "filters=%7B%22until%22%3A%5B%2210m%22%5D%2C%22label%22%3A%5B%22a%3D1%22%5D%2C%22label!%22%3A%5B%22b%22%5D%7D",
            ),
            now,
        )
        .unwrap();
        let labels = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let old = now - Duration::from_secs(3600);
        assert!(selection.matches(old, &labels(&[("a", "1")])));
        assert!(!selection.matches(now, &labels(&[("a", "1")])), "too new");
        assert!(!selection.matches(old, &labels(&[("a", "2")])));
        assert!(!selection.matches(old, &labels(&[("a", "1"), ("b", "")])));
        assert!(Selection::default().matches(now, &BTreeMap::new()));
    }
}
