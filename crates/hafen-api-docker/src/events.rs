//! `GET /events`: the daemon's [`EventBus`] as Docker clients read it, one JSON object per line
//! (`events.Message`), streamed until `until` or until the client goes away.
//!
//! As in Moby, recent events are replayed only if the request has `since` or `until`, and both
//! are Unix timestamps (`seconds[.nanoseconds]`; the `docker` CLI converts durations and dates
//! before sending them).

use hafen_core::events::{Event, EventBus, EventFilter, EventType, Window};
use hyper::StatusCode;
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use serde_json::{Map, Value, json};

use crate::query::Query;
use crate::{ApiResponse, body, error_response};

/// Events buffered for a client that reads slowly; the bus drops events for it beyond its own
/// buffer.
const STREAM_BUFFER: usize = 16;

/// Answers `GET /events`.
pub(crate) fn handle(bus: &EventBus, query: &Query) -> ApiResponse {
    let window = match window(query) {
        Ok(window) => window,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
    };
    let filter = match query.filters() {
        Ok(filters) => EventFilter::new(filters.0),
        Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
    };
    let (replay, mut subscription) = bus.subscribe(filter, window);
    let (sender, response_body) = body::stream(STREAM_BUFFER);
    tokio::spawn(async move {
        for event in replay {
            if sender.send(Bytes::from(line(&event))).await.is_err() {
                return;
            }
        }
        loop {
            // Ends at `until`, or when the client goes away.
            let event = tokio::select! {
                event = subscription.next() => event,
                () = sender.closed() => None,
            };
            let Some(event) = event else { break };
            if sender.send(Bytes::from(line(&event))).await.is_err() {
                break;
            }
        }
        if subscription.missed() > 0 {
            tracing::warn!(
                missed = subscription.missed(),
                "an events client read too slowly and missed events"
            );
        }
    });
    let mut response = hyper::Response::new(response_body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// `since` and `until` of the request; `since` after `until` is an error, as in Moby.
fn window(query: &Query) -> Result<Window, String> {
    let since = timestamp(query.get("since"))?;
    let until = timestamp(query.get("until"))?;
    if let (Some(since), Some(until)) = (since, until)
        && since > until
    {
        return Err(format!(
            "`since` time ({}) cannot be after `until` time ({})",
            query.get("since").unwrap_or_default(),
            query.get("until").unwrap_or_default()
        ));
    }
    Ok(Window { since, until })
}

/// A Unix timestamp `seconds[.fraction]` in nanoseconds; `None` if missing or empty.
fn timestamp(value: Option<&str>) -> Result<Option<i64>, String> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let invalid = || format!("invalid timestamp {value:?}: expected seconds[.nanoseconds]");
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    let seconds: i64 = seconds.parse().map_err(|_| invalid())?;
    if fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let nanos: i64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<9}").parse().map_err(|_| invalid())?
    };
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|n| n.checked_add(if seconds < 0 { -nanos } else { nanos }))
        .map(Some)
        .ok_or_else(invalid)
}

/// `event` as Moby's JSON (`events.Message`), with a newline. Container and image events also
/// carry the deprecated `status`, `id` and `from` fields, which API versions up to 1.51 send.
pub(crate) fn line(event: &Event) -> Vec<u8> {
    let mut message = Map::new();
    match event.kind {
        EventType::Container => {
            message.insert("status".into(), json!(event.action));
            message.insert("id".into(), json!(event.actor_id));
            if let Some(image) = event.attributes.get("image") {
                message.insert("from".into(), json!(image));
            }
        }
        EventType::Image => {
            message.insert("status".into(), json!(event.action));
            message.insert("id".into(), json!(event.actor_id));
        }
        EventType::Network | EventType::Volume | EventType::Daemon | EventType::Builder => {}
    }
    message.insert("Type".into(), json!(event.kind.as_str()));
    message.insert("Action".into(), json!(event.action));
    message.insert(
        "Actor".into(),
        json!({"ID": event.actor_id, "Attributes": event.attributes}),
    );
    message.insert("scope".into(), json!(event.scope));
    message.insert(
        "time".into(),
        json!(event.time_nano.div_euclid(1_000_000_000)),
    );
    message.insert("timeNano".into(), json!(event.time_nano));
    let mut bytes = Value::Object(message).to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use http_body_util::BodyExt as _;

    use super::*;

    fn event(kind: EventType, action: &str, attributes: &[(&str, &str)]) -> Event {
        let attributes: BTreeMap<String, String> = attributes
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let mut event = Event::now(kind, action, "abc123", attributes);
        event.time_nano = 1_700_000_000_123_456_789;
        event
    }

    #[test]
    fn container_events_as_moby_writes_them() {
        let line = line(&event(
            EventType::Container,
            "start",
            &[("image", "alpine"), ("name", "web")],
        ));
        assert_eq!(line.last(), Some(&b'\n'));
        let message: Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(
            message,
            json!({
                "status": "start",
                "id": "abc123",
                "from": "alpine",
                "Type": "container",
                "Action": "start",
                "Actor": {"ID": "abc123", "Attributes": {"image": "alpine", "name": "web"}},
                "scope": "local",
                "time": 1_700_000_000,
                "timeNano": 1_700_000_000_123_456_789_i64,
            })
        );
    }

    #[test]
    fn image_events_have_no_from_and_others_no_legacy_fields() {
        let image: Value =
            serde_json::from_slice(&line(&event(EventType::Image, "pull", &[]))).expect("json");
        assert_eq!(image["status"], "pull");
        assert_eq!(image["id"], "abc123");
        assert!(image.get("from").is_none());
        let network: Value =
            serde_json::from_slice(&line(&event(EventType::Network, "create", &[]))).expect("json");
        assert!(network.get("status").is_none());
        assert_eq!(network["Type"], "network");
    }

    #[test]
    fn parses_unix_timestamps() {
        assert_eq!(timestamp(None), Ok(None));
        assert_eq!(timestamp(Some("")), Ok(None));
        assert_eq!(timestamp(Some("12")), Ok(Some(12_000_000_000)));
        assert_eq!(timestamp(Some("12.000000005")), Ok(Some(12_000_000_005)));
        assert_eq!(timestamp(Some("12.5")), Ok(Some(12_500_000_000)));
        assert!(timestamp(Some("10m")).is_err());
        assert!(timestamp(Some("1.0000000001")).is_err());
        assert!(timestamp(Some("1.-5")).is_err());
    }

    #[test]
    fn since_after_until_is_an_error() {
        let query = Query::parse(Some("since=20&until=10"));
        assert!(
            window(&query)
                .expect_err("since > until")
                .contains("cannot be after")
        );
        let query = Query::parse(Some("since=10&until=20"));
        assert_eq!(
            window(&query),
            Ok(Window {
                since: Some(10_000_000_000),
                until: Some(20_000_000_000)
            })
        );
    }

    async fn body_text(response: ApiResponse) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("infallible")
            .to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn replays_and_ends_at_until() {
        let bus = EventBus::new();
        bus.publish(event(EventType::Container, "create", &[]));
        bus.publish(event(EventType::Image, "pull", &[]));
        // `until` in the past: the matching recent events, then the end.
        let query = Query::parse(Some(
            "since=0&until=1750000000&filters=%7B%22type%22%3A%5B%22image%22%5D%7D",
        ));
        let response = handle(&bus, &query);
        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert_eq!(lines[0]["Action"], "pull");
    }

    #[tokio::test]
    async fn streams_new_events() {
        let bus = EventBus::new();
        bus.publish(event(EventType::Container, "create", &[]));
        let response = handle(&bus, &Query::parse(None));
        let mut body = response.into_body();
        bus.publish(event(EventType::Container, "start", &[]));
        let frame = body
            .frame()
            .await
            .expect("a frame")
            .expect("infallible")
            .into_data()
            .expect("data");
        let line: Value = serde_json::from_slice(&frame).expect("json");
        assert_eq!(line["Action"], "start", "no replay without since");
        // The client goes away: the stream task ends and unsubscribes.
        drop(body);
        for _ in 0..100 {
            if bus.subscribers() == 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the subscription outlived the client");
    }

    #[tokio::test]
    async fn rejects_bad_parameters() {
        let bus = EventBus::new();
        for query in ["since=x", "until=1.x", "filters=nope", "since=5&until=4"] {
            let response = handle(&bus, &Query::parse(Some(query)));
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        }
    }
}
