//! Live Activity pushes (MSG-23): the delivery trait and the
//! APNs body shapes of TS `apns-activity.ts` (W20). The HTTP/2
//! APNs client itself lands with MTG-15; until then no provider
//! is built and the feature stays off, exactly as TS leaves
//! `WorkActivities` undefined without APNs settings. The
//! trait is the plug point MTG-15's client implements.

use rakazo_contracts::work_activity::{ActivityPushResult, WorkActivityPush};
use serde_json::{Map, Value, json};

/// A step update that never arrives is replaced by the next;
/// give each a few minutes (TS `UPDATE_LIFETIME_SECONDS`).
pub const UPDATE_LIFETIME_SECONDS: i64 = 5 * 60;
/// iOS removes a Live Activity after 8 hours anyway.
pub const ACTIVITY_LIFETIME_SECONDS: i64 = 8 * 60 * 60;

/// Boxed send future (the db crate's `BoxFuture` twin).
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Delivers updates to one phone's live status card, and
/// starts one on a phone that has none (TS
/// `WorkActivityPushProvider`).
pub trait ActivityPush: Send + Sync {
    /// Update or end the card the token belongs to.
    fn send<'a>(
        &'a self,
        token: &'a str,
        push: &'a WorkActivityPush,
    ) -> BoxFuture<'a, ActivityPushResult>;

    /// Start a card; `token` is the phone's token for starting
    /// cards, not a card's.
    fn start<'a>(
        &'a self,
        token: &'a str,
        push: &'a WorkActivityPush,
    ) -> BoxFuture<'a, ActivityPushResult>;
}

/// `<bundle id>.push-type.liveactivity` (W20).
pub fn activity_topic(bundle_id: &str) -> String {
    format!("{bundle_id}.push-type.liveactivity")
}

/// One APNs request for a card update or end (W20): priority
/// 10 urgent, else 5; expiration `at + 300s` for updates,
/// `at + 28,800s` for ends; an end also carries
/// `dismissal-date`.
pub fn update_request(bundle_id: &str, push: &WorkActivityPush) -> Value {
    let mut aps = Map::new();
    aps.insert("timestamp".to_owned(), json!(push.at));
    aps.insert(
        "event".to_owned(),
        json!(if push.ended { "end" } else { "update" }),
    );
    aps.insert("content-state".to_owned(), Value::Object(push.state.to_json()));
    if push.ended {
        aps.insert("dismissal-date".to_owned(), json!(push.at));
    }
    json!({
        "topic": activity_topic(bundle_id),
        "pushType": "liveactivity",
        "priority": if push.urgent { 10 } else { 5 },
        "expiration": push.at
            + if push.ended { ACTIVITY_LIFETIME_SECONDS } else { UPDATE_LIFETIME_SECONDS },
        "body": { "aps": aps },
    })
}

/// One APNs request to start a card (W20): priority 10,
/// expiration `at + 300s`, the start attributes, a push token
/// asked for, and an alert carrying the first row's title
/// and line.
pub fn start_request(bundle_id: &str, push: &WorkActivityPush) -> Value {
    let first = push.state.rows.first();
    let mut aps = Map::new();
    aps.insert("timestamp".to_owned(), json!(push.at));
    aps.insert("event".to_owned(), json!("start"));
    aps.insert(
        "attributes-type".to_owned(),
        json!("WorkActivityAttributes"),
    );
    aps.insert("attributes".to_owned(), json!({}));
    aps.insert("content-state".to_owned(), Value::Object(push.state.to_json()));
    aps.insert("input-push-token".to_owned(), json!(1));
    aps.insert(
        "alert".to_owned(),
        json!({
            "title": first.map(|row| row.title.as_str()).unwrap_or_default(),
            "body": first.map(|row| row.line.as_str()).unwrap_or_default(),
        }),
    );
    json!({
        "topic": activity_topic(bundle_id),
        "pushType": "liveactivity",
        "priority": 10,
        "expiration": push.at + UPDATE_LIFETIME_SECONDS,
        "body": { "aps": aps },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_contracts::work_activity::{WorkActivityRow, WorkActivityState};

    fn push(ended: bool, urgent: bool) -> WorkActivityPush {
        WorkActivityPush {
            state: WorkActivityState {
                count: 1,
                waiting: 0,
                rows: vec![WorkActivityRow {
                    status: "working".to_owned(),
                    title: "Helper".to_owned(),
                    line: "writing".to_owned(),
                    space_id: "sp1".to_owned(),
                    bot_id: Some("b1".to_owned()),
                    group_id: None,
                }],
            },
            ended,
            urgent,
            at: 1_700_000_000,
        }
    }

    #[test]
    fn update_body_shape() {
        let request = update_request("com.example.app", &push(false, false));
        assert_eq!(
            request.get("topic").and_then(Value::as_str),
            Some("com.example.app.push-type.liveactivity")
        );
        assert_eq!(
            request.get("pushType").and_then(Value::as_str),
            Some("liveactivity")
        );
        assert_eq!(request.get("priority").and_then(Value::as_i64), Some(5));
        assert_eq!(
            request.get("expiration").and_then(Value::as_i64),
            Some(1_700_000_000 + 300)
        );
        let aps = request.get("body").and_then(|b| b.get("aps")).expect("aps");
        assert_eq!(
            aps.get("timestamp").and_then(Value::as_i64),
            Some(1_700_000_000)
        );
        assert_eq!(aps.get("event").and_then(Value::as_str), Some("update"));
        assert!(aps.get("dismissal-date").is_none());
        assert_eq!(
            aps.get("content-state")
                .and_then(|s| s.get("count"))
                .and_then(Value::as_i64),
            Some(1)
        );
    }

    #[test]
    fn end_body_shape_and_urgent_priority() {
        let request = update_request("com.example.app", &push(true, true));
        assert_eq!(request.get("priority").and_then(Value::as_i64), Some(10));
        assert_eq!(
            request.get("expiration").and_then(Value::as_i64),
            Some(1_700_000_000 + 28_800)
        );
        let aps = request.get("body").and_then(|b| b.get("aps")).expect("aps");
        assert_eq!(aps.get("event").and_then(Value::as_str), Some("end"));
        assert_eq!(
            aps.get("dismissal-date").and_then(Value::as_i64),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn start_body_shape() {
        let request = start_request("com.example.app", &push(false, true));
        assert_eq!(request.get("priority").and_then(Value::as_i64), Some(10));
        assert_eq!(
            request.get("expiration").and_then(Value::as_i64),
            Some(1_700_000_000 + 300)
        );
        let aps = request.get("body").and_then(|b| b.get("aps")).expect("aps");
        assert_eq!(aps.get("event").and_then(Value::as_str), Some("start"));
        assert_eq!(
            aps.get("attributes-type").and_then(Value::as_str),
            Some("WorkActivityAttributes")
        );
        assert_eq!(aps.get("attributes"), Some(&json!({})));
        assert_eq!(aps.get("input-push-token").and_then(Value::as_i64), Some(1));
        assert_eq!(
            aps.get("alert")
                .and_then(|a| a.get("title"))
                .and_then(Value::as_str),
            Some("Helper")
        );
        assert_eq!(
            aps.get("alert")
                .and_then(|a| a.get("body"))
                .and_then(Value::as_str),
            Some("writing")
        );
    }

    #[test]
    fn start_alert_defaults_without_rows() {
        let mut push = push(false, true);
        push.state.rows.clear();
        let request = start_request("com.example.app", &push);
        let aps = request.get("body").and_then(|b| b.get("aps")).expect("aps");
        assert_eq!(
            aps.get("alert")
                .and_then(|a| a.get("title"))
                .and_then(Value::as_str),
            Some("")
        );
    }
}
