//! The daemon's event stream: what happened to containers, images and other objects, in order.
//!
//! Every API serves the same stream: Docker's `GET /events` (`hafen-api-docker`) and
//! `hafen.v1.EventService` (gRPC, for the app, ADR-003). Events have Docker's shape (`Type`,
//! `Action`, `Actor`, `scope`, `timeNano`) and [`EventFilter`] has Docker's filter semantics, so
//! both APIs report and select the same events.
//!
//! [`EventBus`] keeps the most recent events ([`RECENT_EVENTS`], as many as Moby keeps) for
//! subscribers that ask for events `since` a time; nothing is kept on disk, as in Moby. A
//! subscription is a broadcast receiver: publishing never waits for a slow subscriber, which
//! misses events instead ([`Subscription::missed`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;

/// Events kept for `since` (Moby's `eventsLimit`).
pub const RECENT_EVENTS: usize = 256;

/// Events buffered per subscriber before it starts missing them.
const SUBSCRIBER_BUFFER: usize = 256;

/// The scope of every event of a local daemon.
pub const LOCAL_SCOPE: &str = "local";

/// What kind of object an event is about (Docker's `Type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventType {
    Container,
    Image,
    Network,
    Volume,
    Daemon,
    /// The build cache (`prune`).
    Builder,
}

impl EventType {
    /// The name Docker uses (`container`, `image`, ...).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Image => "image",
            Self::Network => "network",
            Self::Volume => "volume",
            Self::Daemon => "daemon",
            Self::Builder => "builder",
        }
    }
}

impl std::fmt::Display for EventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One event (Docker's `events.Message`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: EventType,
    /// What happened: `create`, `start`, `die`, `pull`, ... (Docker's `Action`).
    pub action: String,
    /// The object: a container or image ID, an image reference for `pull` (`Actor.ID`).
    pub actor_id: String,
    /// `name`, `image`, labels, `exitCode`, ... (`Actor.Attributes`).
    pub attributes: BTreeMap<String, String>,
    /// Always [`LOCAL_SCOPE`] for now (Docker's `scope`; `swarm` for cluster objects).
    pub scope: &'static str,
    /// When it happened, in nanoseconds since the Unix epoch (`timeNano`).
    pub time_nano: i64,
}

impl Event {
    /// An event that happens now.
    #[must_use]
    pub fn now(
        kind: EventType,
        action: impl Into<String>,
        actor_id: impl Into<String>,
        attributes: BTreeMap<String, String>,
    ) -> Self {
        Self {
            kind,
            action: action.into(),
            actor_id: actor_id.into(),
            attributes,
            scope: LOCAL_SCOPE,
            time_nano: unix_nanos(SystemTime::now()),
        }
    }
}

/// `time` in nanoseconds since the Unix epoch (negative before it, saturating).
#[must_use]
pub fn unix_nanos(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

/// Which events a subscriber wants, as Docker's `filters` select them: keys must all match,
/// values of one key are alternatives (except `label`, where all must match).
///
/// | Key | Matches |
/// |---|---|
/// | `type` | the event type |
/// | `event` | the action (`exec_start` also matches `exec_start: sh`) |
/// | `container`, `network`, `volume`, `daemon` | actor ID or `name` attribute, also by prefix |
/// | `image` | an image's ID or name, a container's `image` attribute, also without the tag |
/// | `label` | `key` or `key=value` among the attributes |
/// | `scope` | `local` |
///
/// Other keys are accepted and ignored, as Moby does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilter(BTreeMap<String, Vec<String>>);

impl EventFilter {
    /// A filter from `key → values`.
    #[must_use]
    pub fn new(filters: BTreeMap<String, Vec<String>>) -> Self {
        Self(filters)
    }

    /// Adds `value` as an alternative for `key`.
    pub fn add(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.0.entry(key.into()).or_default().push(value.into());
    }

    /// Does `event` pass the filter?
    #[must_use]
    pub fn matches(&self, event: &Event) -> bool {
        let attribute = |key: &str| event.attributes.get(key).map_or("", String::as_str);
        self.matches_action(&event.action)
            && self.exact("type", event.kind.as_str())
            && self.exact("scope", event.scope)
            && ["container", "network", "volume", "daemon"]
                .iter()
                .all(|key| self.fuzzy(key, &event.actor_id) || self.fuzzy(key, attribute("name")))
            && self.matches_image(event)
            && self.matches_labels(&event.attributes)
    }

    fn values(&self, key: &str) -> Option<&[String]> {
        self.0.get(key).map(Vec::as_slice)
    }

    /// No such key, or one of its values is `source`.
    fn exact(&self, key: &str, source: &str) -> bool {
        self.values(key)
            .is_none_or(|values| values.iter().any(|v| v == source))
    }

    /// No such key, or one of its values is `source` or a prefix of it.
    fn fuzzy(&self, key: &str, source: &str) -> bool {
        self.values(key)
            .is_none_or(|values| values.iter().any(|v| source.starts_with(v.as_str())))
    }

    fn matches_action(&self, action: &str) -> bool {
        self.values("event").is_none_or(|values| {
            values.iter().any(|v| {
                v == action
                    || action
                        .split_once(':')
                        .is_some_and(|(prefix, _)| prefix == v)
            })
        })
    }

    fn matches_image(&self, event: &Event) -> bool {
        let name_key = if event.kind == EventType::Image {
            "name"
        } else {
            "image"
        };
        let name = event.attributes.get(name_key).map_or("", String::as_str);
        [
            event.actor_id.as_str(),
            name,
            strip_tag(&event.actor_id),
            strip_tag(name),
        ]
        .iter()
        .any(|source| self.exact("image", source))
    }

    /// Every `label` value is present (`key`) or equal (`key=value`).
    fn matches_labels(&self, attributes: &BTreeMap<String, String>) -> bool {
        self.values("label").is_none_or(|values| {
            values.iter().all(|value| match value.split_once('=') {
                Some((key, expected)) => attributes.get(key).is_some_and(|v| v == expected),
                None => attributes.contains_key(value.as_str()),
            })
        })
    }
}

/// An image reference without its tag (`alpine:3.21` → `alpine`); digests stay.
fn strip_tag(reference: &str) -> &str {
    if reference.contains('@') {
        return reference;
    }
    let last = reference.rfind('/').map_or(0, |slash| slash + 1);
    match reference[last..].rfind(':') {
        Some(colon) => &reference[..last + colon],
        None => reference,
    }
}

/// The time window of a subscription, in nanoseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Window {
    /// Replay recent events from this time on.
    pub since: Option<i64>,
    /// Replay and stream events up to this time; the subscription ends then.
    pub until: Option<i64>,
}

impl Window {
    fn contains(&self, time_nano: i64) -> bool {
        self.since.is_none_or(|since| time_nano >= since)
            && self.until.is_none_or(|until| time_nano <= until)
    }
}

#[derive(Debug)]
struct Inner {
    recent: VecDeque<Event>,
    sender: broadcast::Sender<Event>,
}

/// The daemon's event stream. Cheap to clone; clones share the stream.
#[derive(Debug, Clone)]
pub struct EventBus(Arc<Mutex<Inner>>);

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    #[must_use]
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(SUBSCRIBER_BUFFER);
        Self(Arc::new(Mutex::new(Inner {
            recent: VecDeque::with_capacity(RECENT_EVENTS),
            sender,
        })))
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        // Every critical section leaves the buffer consistent.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `event` to every subscriber and keeps it for later `since` subscriptions.
    pub fn publish(&self, event: Event) {
        let mut inner = self.inner();
        if inner.recent.len() == RECENT_EVENTS {
            inner.recent.pop_front();
        }
        inner.recent.push_back(event.clone());
        // No subscriber is no error.
        let _ = inner.sender.send(event);
    }

    /// Number of current subscribers (`/info`'s `NEventsListener`).
    #[must_use]
    pub fn subscribers(&self) -> usize {
        self.inner().sender.receiver_count()
    }

    /// Subscribes to the events `filter` selects. Returns the recent events within `window`
    /// (only if it has a `since` or an `until`, as Moby replays them) and the subscription for
    /// the events that follow them; no event is missed or seen twice between the two.
    #[must_use]
    pub fn subscribe(&self, filter: EventFilter, window: Window) -> (Vec<Event>, Subscription) {
        let inner = self.inner();
        let replay = if window.since.is_some() || window.until.is_some() {
            inner
                .recent
                .iter()
                .filter(|event| window.contains(event.time_nano) && filter.matches(event))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let receiver = inner.sender.subscribe();
        drop(inner);
        let deadline = window.until.map(|until| {
            let left = until.saturating_sub(unix_nanos(SystemTime::now()));
            tokio::time::Instant::now()
                + std::time::Duration::from_nanos(u64::try_from(left).unwrap_or(0))
        });
        (
            replay,
            Subscription {
                receiver,
                filter,
                until: window.until,
                deadline,
                missed: 0,
            },
        )
    }
}

/// The events after a [`EventBus::subscribe`].
#[derive(Debug)]
pub struct Subscription {
    receiver: broadcast::Receiver<Event>,
    filter: EventFilter,
    until: Option<i64>,
    /// `until` on the runtime's clock.
    deadline: Option<tokio::time::Instant>,
    missed: u64,
}

impl Subscription {
    /// The next matching event; `None` once the bus is gone or `until` has come (by the clock
    /// or by an event after it). Needs a tokio runtime with time enabled if `until` is set.
    pub async fn next(&mut self) -> Option<Event> {
        match self.deadline {
            None => self.receive().await,
            Some(deadline) => tokio::time::timeout_at(deadline, self.receive())
                .await
                .ok()
                .flatten(),
        }
    }

    async fn receive(&mut self) -> Option<Event> {
        loop {
            match self.receiver.recv().await {
                Ok(event) => {
                    if self.until.is_some_and(|until| event.time_nano > until) {
                        return None;
                    }
                    if self.filter.matches(&event) {
                        return Some(event);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => self.missed += missed,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Events this subscriber missed because it read too slowly.
    #[must_use]
    pub fn missed(&self) -> u64 {
        self.missed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: EventType, action: &str, id: &str, attributes: &[(&str, &str)]) -> Event {
        Event::now(
            kind,
            action,
            id,
            attributes
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    fn filter(pairs: &[(&str, &str)]) -> EventFilter {
        let mut filter = EventFilter::default();
        for (key, value) in pairs {
            filter.add(*key, *value);
        }
        filter
    }

    fn container(action: &str) -> Event {
        event(
            EventType::Container,
            action,
            "4f2a9c0d1e",
            &[
                ("name", "web"),
                ("image", "nginx:1.27"),
                ("com.example.team", "infra"),
            ],
        )
    }

    #[test]
    fn an_empty_filter_matches_everything() {
        assert!(EventFilter::default().matches(&container("start")));
    }

    #[test]
    fn filters_by_type_and_action() {
        assert!(filter(&[("type", "container")]).matches(&container("start")));
        assert!(!filter(&[("type", "image")]).matches(&container("start")));
        assert!(filter(&[("event", "die"), ("event", "start")]).matches(&container("start")));
        assert!(!filter(&[("event", "die")]).matches(&container("start")));
        assert!(filter(&[("event", "exec_start")]).matches(&container("exec_start: sh -c true")));
        assert!(filter(&[("type", "container"), ("event", "start")]).matches(&container("start")));
        assert!(!filter(&[("type", "image"), ("event", "start")]).matches(&container("start")));
    }

    #[test]
    fn filters_containers_by_id_prefix_or_name() {
        for value in ["4f2a9c0d1e", "4f2a", "web", "we"] {
            assert!(
                filter(&[("container", value)]).matches(&container("start")),
                "{value}"
            );
        }
        assert!(!filter(&[("container", "db")]).matches(&container("start")));
    }

    #[test]
    fn filters_by_image_with_or_without_tag() {
        for value in ["nginx:1.27", "nginx"] {
            assert!(
                filter(&[("image", value)]).matches(&container("start")),
                "{value}"
            );
        }
        assert!(!filter(&[("image", "nginx:1.26")]).matches(&container("start")));
        let pull = event(
            EventType::Image,
            "pull",
            "alpine:3.21",
            &[("name", "alpine:3.21")],
        );
        assert!(filter(&[("image", "alpine")]).matches(&pull));
        let tag = event(
            EventType::Image,
            "tag",
            "sha256:abc",
            &[("name", "localhost:5000/app:v1")],
        );
        assert!(filter(&[("image", "sha256:abc")]).matches(&tag));
        assert!(filter(&[("image", "localhost:5000/app")]).matches(&tag));
        assert!(!filter(&[("image", "localhost")]).matches(&tag));
    }

    #[test]
    fn labels_must_all_match() {
        assert!(filter(&[("label", "com.example.team")]).matches(&container("start")));
        assert!(filter(&[("label", "com.example.team=infra")]).matches(&container("start")));
        assert!(!filter(&[("label", "com.example.team=web")]).matches(&container("start")));
        assert!(
            !filter(&[("label", "com.example.team"), ("label", "other")])
                .matches(&container("start"))
        );
    }

    #[test]
    fn scope_and_unknown_keys() {
        assert!(filter(&[("scope", "local")]).matches(&container("start")));
        assert!(!filter(&[("scope", "swarm")]).matches(&container("start")));
        assert!(filter(&[("plugin-less", "x")]).matches(&container("start")));
    }

    #[test]
    fn strips_tags_but_not_ports_or_digests() {
        assert_eq!(strip_tag("alpine:3.21"), "alpine");
        assert_eq!(strip_tag("localhost:5000/app"), "localhost:5000/app");
        assert_eq!(strip_tag("localhost:5000/app:v1"), "localhost:5000/app");
        assert_eq!(strip_tag("alpine@sha256:abc"), "alpine@sha256:abc");
        assert_eq!(strip_tag(""), "");
    }

    #[tokio::test]
    async fn streams_new_events_to_subscribers() {
        let bus = EventBus::new();
        bus.publish(container("create"));
        let (replay, mut subscription) = bus.subscribe(EventFilter::default(), Window::default());
        assert!(replay.is_empty(), "no replay without since/until");
        assert_eq!(bus.subscribers(), 1);
        bus.publish(container("start"));
        assert_eq!(subscription.next().await.expect("event").action, "start");
        drop(subscription);
        assert_eq!(bus.subscribers(), 0);
    }

    #[tokio::test]
    async fn replays_recent_events_in_the_window() {
        let bus = EventBus::new();
        let mut times = Vec::new();
        for (i, action) in ["create", "start", "die"].into_iter().enumerate() {
            let mut event = container(action);
            event.time_nano = 1_000 + i64::try_from(i).expect("small");
            times.push(event.time_nano);
            bus.publish(event);
        }
        let actions = |events: Vec<Event>| events.into_iter().map(|e| e.action).collect::<Vec<_>>();
        let since = |since| Window {
            since: Some(since),
            until: None,
        };
        let (replay, _) = bus.subscribe(EventFilter::default(), since(0));
        assert_eq!(actions(replay), ["create", "start", "die"]);
        let (replay, _) = bus.subscribe(EventFilter::default(), since(times[1]));
        assert_eq!(actions(replay), ["start", "die"]);
        let window = Window {
            since: Some(0),
            until: Some(times[1]),
        };
        let (replay, _) = bus.subscribe(EventFilter::default(), window);
        assert_eq!(actions(replay), ["create", "start"]);
        let (replay, _) = bus.subscribe(filter(&[("event", "die")]), since(0));
        assert_eq!(actions(replay), ["die"]);
    }

    #[test]
    fn keeps_only_the_most_recent_events() {
        let bus = EventBus::new();
        for i in 0..RECENT_EVENTS + 10 {
            bus.publish(container(&format!("a{i}")));
        }
        let (replay, _) = bus.subscribe(
            EventFilter::default(),
            Window {
                since: Some(0),
                until: None,
            },
        );
        assert_eq!(replay.len(), RECENT_EVENTS);
        assert_eq!(replay[0].action, "a10");
    }

    #[tokio::test]
    async fn a_subscription_skips_unmatched_events_and_ends_after_until() {
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            filter(&[("event", "die")]),
            Window {
                since: None,
                until: Some(i64::MAX - 1),
            },
        );
        bus.publish(container("start"));
        bus.publish(container("die"));
        assert_eq!(subscription.next().await.expect("event").action, "die");
        let mut late = container("die");
        late.time_nano = i64::MAX;
        bus.publish(late);
        assert!(subscription.next().await.is_none());
    }

    #[tokio::test]
    async fn a_subscription_ends_at_until_by_the_clock() {
        let bus = EventBus::new();
        let now = unix_nanos(SystemTime::now());
        let (_, mut past) = bus.subscribe(
            EventFilter::default(),
            Window {
                since: None,
                until: Some(now - 1),
            },
        );
        assert!(past.next().await.is_none());
        let (_, mut soon) = bus.subscribe(
            EventFilter::default(),
            Window {
                since: None,
                until: Some(now + 50_000_000),
            },
        );
        let started = std::time::Instant::now();
        assert!(soon.next().await.is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_slow_subscriber_misses_events_instead_of_blocking() {
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(EventFilter::default(), Window::default());
        for i in 0..SUBSCRIBER_BUFFER + 5 {
            bus.publish(container(&format!("a{i}")));
        }
        assert_eq!(subscription.next().await.expect("event").action, "a5");
        assert_eq!(subscription.missed(), 5);
    }

    #[test]
    fn unix_nanos_of_the_epoch_and_before() {
        assert_eq!(unix_nanos(UNIX_EPOCH), 0);
        let before = UNIX_EPOCH - std::time::Duration::from_nanos(5);
        assert_eq!(unix_nanos(before), -5);
    }
}
