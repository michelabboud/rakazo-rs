#![allow(dead_code, clippy::too_many_arguments)]

//! CON-25 acceptance over a loopback mock of the proxy
//! endpoint: same-key 409 reconciliation, outage split
//! (POST uncertain, GET unavailable), Outlook DST rules,
//! refused calendar ids, refusal detail text, and zone
//! mapping.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rakazo_adapters::apps::composio::calendar::{
    CalendarData, CalendarFailureStatus, CalendarOperation, CalendarRef,
    CalendarResponse, CalendarSource, ComposioCalendars, ConnectedCalendars, CreateEventInput,
    EventDraft, EventTiming, ListCalendarsInput, ListEventsInput,
};
use rakazo_adapters::apps::composio::client::ComposioClient;
use rakazo_adapters::apps::provider::{AppContext, ConnectedAccount};

struct Resp {
    status: u16,
    body: Value,
    delay: Duration,
}

impl Resp {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body,
            delay: Duration::ZERO,
        }
    }
    fn err(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            delay: Duration::ZERO,
        }
    }
    fn hang() -> Self {
        Self {
            status: 200,
            body: Value::Null,
            delay: Duration::from_secs(10),
        }
    }
}

#[derive(Clone)]
struct Req {
    path: String,
    body: Value,
}

struct Mock {
    base: String,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    async fn start(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock binds");
        let base = format!("http://{}", listener.local_addr().expect("mock addr"));
        let handler = Arc::new(handler);
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let hits_task = hits.clone();
        let bodies_task = bodies.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let hits = hits_task.clone();
                let bodies = bodies_task.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(pos) = buf
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                                {
                                    break pos;
                                }
                            }
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_string();
                    let mut content_length = 0usize;
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':')
                            && name.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    {
                        let mut guard = hits.lock().expect("hits lock");
                        *guard.entry(path.clone()).or_insert(0) += 1;
                    }
                    if path == "/api/v3.1/tools/execute/proxy" {
                        bodies.lock().expect("bodies lock").push(parsed.clone());
                    }
                    let resp = handler(&Req {
                        path: path.clone(),
                        body: parsed,
                    });
                    if resp.delay > Duration::ZERO {
                        tokio::time::sleep(resp.delay).await;
                    }
                    let payload = resp.body.to_string();
                    let answer = format!(
                        "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp.status,
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        Self { base, hits, bodies }
    }

    fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .expect("hits lock")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn proxy_bodies(&self) -> Vec<Value> {
        self.bodies.lock().expect("bodies lock").clone()
    }
}

fn provider(mock: &Mock) -> ComposioCalendars {
    ComposioCalendars::new(ComposioClient::new(
        Some("test-key".to_string()),
        &mock.base,
    ))
}

fn context() -> AppContext {
    let mut ctx = AppContext::new("space1", "user1", vec![]);
    ctx.deadline = Some(Instant::now() + Duration::from_secs(10));
    ctx
}

fn connection(external_id: &str) -> ConnectedAccount {
    ConnectedAccount {
        connection_id: "conn1".to_string(),
        connector_id: "composio".to_string(),
        external_id: external_id.to_string(),
        subject: String::new(),
        display_name: "Work".to_string(),
        provider_ref: Some("ca_ref".to_string()),
        organization_id: None,
    }
}

fn calendar_ref(calendar_id: &str) -> CalendarRef {
    CalendarRef {
        source: CalendarSource::Connected,
        account_id: "conn1".to_string(),
        calendar_id: calendar_id.to_string(),
    }
}

fn timed_draft(start: &str, end: &str, zone: &str) -> EventDraft {
    EventDraft {
        title: "Practice".to_string(),
        timing: EventTiming {
            all_day: false,
            start: start.to_string(),
            end: end.to_string(),
            time_zone: zone.to_string(),
        },
        location: None,
        notes: None,
        recurrence: None,
    }
}

fn active_accounts(req: &Req) -> Option<Resp> {
    if req.path == "/api/v3.1/connected_accounts" {
        return Some(Resp::ok(json!({
            "items": [{ "id": "ca_ref", "status": "ACTIVE" }],
            "next_cursor": null
        })));
    }
    None
}

fn proxy_answer(status: u16, data: Value) -> Resp {
    Resp::ok(json!({ "status": status, "data": data }))
}

/// Acceptance 1 (G3): the same write key twice — the
/// second POST meets 409 and the read-back proves one
/// event; a foreign event under our id is uncertain.
#[tokio::test]
async fn google_create_reconciles_same_key() {
    let foreign = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let foreign_flag = foreign.clone();
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let post_count = posts.clone();
    let mock = Mock::start(move |req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        if req.path != "/api/v3.1/tools/execute/proxy" {
            return Resp::err(404, json!({ "message": "unmocked" }));
        }
        let inner = &req.body;
        let endpoint = inner
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let method = inner
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if endpoint.contains("/calendarList/") {
            return proxy_answer(
                200,
                json!({ "id": "my cal", "accessRole": "writer" }),
            );
        }
        if method == "POST" {
            let n = post_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = inner.get("body").cloned().unwrap_or(Value::Null);
            return proxy_answer(if n == 0 { 201 } else { 409 }, body);
        }
        // GET one event (the 409 read-back).
        let id = endpoint.rsplit('/').next().unwrap_or_default().to_string();
        let property = if foreign_flag.load(std::sync::atomic::Ordering::SeqCst) {
            "someone-elses-request".to_string()
        } else {
            id.clone()
        };
        proxy_answer(
            200,
            json!({
                "id": id,
                "extendedProperties": { "private": { "rakazoRequest": property } }
            }),
        )
    })
    .await;

    let provider = provider(&mock);
    let operation = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: timed_draft(
                "2026-10-16T08:00:00-04:00",
                "2026-10-16T09:00:00-04:00",
                "America/New_York",
            ),
        },
    };
    let first = provider
        .calendar(&connection("googlecalendar"), &operation, "same effect", &context())
        .await
        .expect("first create");
    let second = provider
        .calendar(&connection("googlecalendar"), &operation, "same effect", &context())
        .await
        .expect("second create");
    assert_eq!(first, second, "same key, one event, both ok");
    let CalendarResponse::Ok(CalendarData::Created { id, .. }) = &first else {
        panic!("created expected: {first:?}");
    };
    assert_eq!(id.len(), 64, "id is the write-key hash: {id}");
    assert!(id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 2);

    // The posted body carries the hash as id and private
    // property (G3).
    let bodies = mock.proxy_bodies();
    let posted = bodies
        .iter()
        .filter_map(|body| body.get("body"))
        .next()
        .expect("a posted event");
    assert_eq!(posted["id"], *id);
    assert_eq!(posted["extendedProperties"]["private"]["rakazoRequest"], *id);

    foreign.store(true, std::sync::atomic::Ordering::SeqCst);
    let third = provider
        .calendar(&connection("googlecalendar"), &operation, "same effect", &context())
        .await
        .expect("foreign read-back");
    assert_eq!(
        third,
        CalendarResponse::uncertain(),
        "a foreign event under our id is uncertain"
    );
}

/// Acceptance 2 (A3): a POST with no answer is uncertain;
/// a GET with no answer is unavailable.
#[tokio::test]
async fn outage_splits_post_and_get() {
    let mock = Mock::start(|req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        if req.path == "/api/v3.1/tools/execute/proxy" {
            let method = req
                .body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let endpoint = req
                .body
                .get("endpoint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if method == "POST" || endpoint.contains("/calendarList/") {
                return Resp::hang();
            }
            return Resp::hang();
        }
        Resp::err(404, json!({ "message": "unmocked" }))
    })
    .await;
    let provider = provider(&mock);

    let mut short = context();
    short.deadline = Some(Instant::now() + Duration::from_millis(400));
    let create = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: timed_draft(
                "2026-10-16T08:00:00Z",
                "2026-10-16T09:00:00Z",
                "UTC",
            ),
        },
    };
    // The calendar read hangs first: nothing was sent, so
    // the answer is unavailable, not uncertain.
    let read_first = provider
        .calendar(&connection("googlecalendar"), &create, "k1", &short)
        .await
        .expect("hanging read answers");
    assert_eq!(read_first, CalendarResponse::unavailable());

    let list = CalendarOperation::ListCalendars {
        input: ListCalendarsInput {
            source: CalendarSource::Connected,
            account_id: None,
        },
    };
    let listed = provider
        .calendar(&connection("googlecalendar"), &list, "k2", &short)
        .await
        .expect("hanging list answers");
    assert_eq!(listed, CalendarResponse::unavailable());
}

/// Acceptance 2b (A3): once the POST itself hangs, the
/// answer is uncertain.
#[tokio::test]
async fn outage_after_post_is_uncertain() {
    let mock = Mock::start(|req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        if req.path == "/api/v3.1/tools/execute/proxy" {
            let endpoint = req
                .body
                .get("endpoint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let method = req
                .body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method == "POST" {
                return Resp::hang();
            }
            if endpoint.contains("/calendarList/") {
                return proxy_answer(
                    200,
                    json!({ "id": "my cal", "accessRole": "owner" }),
                );
            }
        }
        Resp::err(404, json!({ "message": "unmocked" }))
    })
    .await;
    let provider = provider(&mock);
    let mut short = context();
    short.deadline = Some(Instant::now() + Duration::from_millis(400));
    let create = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: timed_draft(
                "2026-10-16T08:00:00Z",
                "2026-10-16T09:00:00Z",
                "UTC",
            ),
        },
    };
    let answered = provider
        .calendar(&connection("googlecalendar"), &create, "k3", &short)
        .await
        .expect("hanging post answers");
    assert_eq!(answered, CalendarResponse::uncertain());
}

/// Acceptance 4 (P1/A2): dot segments, slashes, Google's
/// `primary`, a device source, and another account's
/// calendar answer unavailable with no proxy call.
#[tokio::test]
async fn refused_calendar_ids() {
    let mock = Mock::start(|req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        Resp::err(404, json!({ "message": "unmocked" }))
    })
    .await;
    let provider = provider(&mock);
    for bad in ["..", ".", "a/b", "a\\b", "primary", "Primary"] {
        let operation = CalendarOperation::ListCalendarEvents {
            input: ListEventsInput {
                calendar: calendar_ref(bad),
                window: rakazo_adapters::apps::composio::calendar::CalendarWindow {
                    from: "2026-10-01T00:00:00Z".to_string(),
                    to: "2026-11-01T00:00:00Z".to_string(),
                },
            },
        };
        let answered = provider
            .calendar(&connection("googlecalendar"), &operation, "k", &context())
            .await
            .expect("refused id answers");
        assert_eq!(answered, CalendarResponse::unavailable(), "id {bad:?}");
    }
    // Another account's calendar (A2) and a device ref.
    for target in [
        CalendarRef {
            source: CalendarSource::Connected,
            account_id: "someone-else".to_string(),
            calendar_id: "my cal".to_string(),
        },
        CalendarRef {
            source: CalendarSource::Device,
            account_id: "conn1".to_string(),
            calendar_id: "my cal".to_string(),
        },
    ] {
        let operation = CalendarOperation::ListCalendarEvents {
            input: ListEventsInput {
                calendar: target,
                window: rakazo_adapters::apps::composio::calendar::CalendarWindow {
                    from: "2026-10-01T00:00:00Z".to_string(),
                    to: "2026-11-01T00:00:00Z".to_string(),
                },
            },
        };
        let answered = provider
            .calendar(&connection("outlook"), &operation, "k", &context())
            .await
            .expect("foreign calendar answers");
        assert_eq!(answered, CalendarResponse::unavailable());
    }
    assert_eq!(
        mock.hits("/api/v3.1/tools/execute/proxy"),
        0,
        "no proxy call for refused targets"
    );
}

/// Acceptance 5 (P2): a 403 with a message and a known
/// code names the cause and the fix; a rate limit answers
/// unavailable with the same detail shape.
#[tokio::test]
async fn refusal_detail_text() {
    let mode = Arc::new(Mutex::new("disabled".to_string()));
    let mode_ref = mode.clone();
    let mock = Mock::start(move |req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        if req.path == "/api/v3.1/tools/execute/proxy" {
            return match mode_ref.lock().expect("mode").as_str() {
                "disabled" => proxy_answer(
                    403,
                    json!({ "error": {
                        "code": 403,
                        "message": "Google Calendar API has not been used in project 123 before or it is disabled"
                    }}),
                ),
                "ratelimit" => proxy_answer(
                    403,
                    json!({ "error": {
                        "message": "Rate Limit Exceeded",
                        "errors": [{ "reason": "rateLimitExceeded" }]
                    }}),
                ),
                _ => proxy_answer(
                    403,
                    json!({ "error": { "code": "ErrorAccessDenied", "message": "Access is denied." }}),
                ),
            };
        }
        Resp::err(404, json!({ "message": "unmocked" }))
    })
    .await;
    let provider = provider(&mock);
    let list = CalendarOperation::ListCalendars {
        input: ListCalendarsInput {
            source: CalendarSource::Connected,
            account_id: None,
        },
    };

    let answered = provider
        .calendar(&connection("googlecalendar"), &list, "k", &context())
        .await
        .expect("403 answers");
    let CalendarResponse::Failure(failure) = &answered else {
        panic!("failure expected: {answered:?}");
    };
    assert_eq!(failure.status, CalendarFailureStatus::Denied);
    let detail = failure.detail.clone().expect("detail present");
    assert!(
        detail.starts_with("Google Calendar API has not been used in project 123"),
        "{detail}"
    );
    assert!(detail.contains("has not been used in project"), "{detail}");
    assert!(
        detail.ends_with("Reconnecting will not help."),
        "recovery hint appended: {detail}"
    );

    *mode.lock().expect("mode") = "ratelimit".to_string();
    let answered = provider
        .calendar(&connection("outlook"), &list, "k", &context())
        .await
        .expect("rate limit answers");
    let CalendarResponse::Failure(failure) = &answered else {
        panic!("failure expected: {answered:?}");
    };
    assert_eq!(failure.status, CalendarFailureStatus::Unavailable);
    assert_eq!(
        failure.detail.as_deref(),
        Some("Rate Limit Exceeded. The provider is limiting requests; try again in a few minutes. Reconnecting will not help.")
    );
}

/// Acceptance 3+6 (O2/O3): the repeated autumn hour is
/// refused before sending; the spring-forward day posts
/// with shifted wall times; whole days post at midnight;
/// Windows zones map to whole days in the local zone and
/// an unknown zone keeps the instant.
#[tokio::test]
async fn outlook_dst_and_zones() {
    let mock = Mock::start(|req| {
        if let Some(resp) = active_accounts(req) {
            return resp;
        }
        if req.path != "/api/v3.1/tools/execute/proxy" {
            return Resp::err(404, json!({ "message": "unmocked" }));
        }
        let endpoint = req
            .body
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let method = req
            .body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if endpoint.ends_with("/calendarView") {
            return proxy_answer(
                200,
                json!({ "value": [
                    {
                        "id": "berlin-day",
                        "subject": "Berlin day",
                        "isAllDay": true,
                        "start": { "dateTime": "2026-01-15T23:30:00.0000000", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-01-16T23:30:00.0000000", "timeZone": "UTC" },
                        "originalStartTimeZone": "W. Europe Standard Time",
                        "originalEndTimeZone": "W. Europe Standard Time"
                    },
                    {
                        "id": "custom-day",
                        "subject": "Custom day",
                        "isAllDay": true,
                        "start": { "dateTime": "2026-01-15T23:30:00.0000000", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-01-16T23:30:00.0000000", "timeZone": "UTC" },
                        "originalStartTimeZone": "Custom Zone",
                        "originalEndTimeZone": "Custom Zone"
                    }
                ]}),
            );
        }
        if method == "GET" {
            return proxy_answer(
                200,
                json!({ "id": "my cal", "name": "Work", "canEdit": true }),
            );
        }
        proxy_answer(201, json!({ "id": "saved-1" }))
    })
    .await;
    let provider = provider(&mock);

    // Autumn repeated hour (01:30 occurs twice): refused
    // before anything is sent.
    let autumn = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: timed_draft(
                "2026-11-01T05:30:00Z",
                "2026-11-01T06:30:00Z",
                "America/New_York",
            ),
        },
    };
    let answered = provider
        .calendar(&connection("outlook"), &autumn, "dst1", &context())
        .await
        .expect("autumn answers");
    assert_eq!(
        answered,
        CalendarResponse::Failure(rakazo_adapters::apps::composio::calendar::CalendarFailure {
            status: CalendarFailureStatus::Unsupported,
            detail: None,
        })
    );
    let posts: Vec<Value> = mock
        .proxy_bodies()
        .into_iter()
        .filter(|body| body.get("method").and_then(Value::as_str) == Some("POST"))
        .collect();
    assert!(posts.is_empty(), "nothing sent for the repeated hour");

    // Spring forward: 01:30 EST to 03:30 EDT posts with
    // those wall times.
    let spring = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: timed_draft(
                "2026-03-08T06:30:00Z",
                "2026-03-08T07:30:00Z",
                "America/New_York",
            ),
        },
    };
    let answered = provider
        .calendar(&connection("outlook"), &spring, "dst2", &context())
        .await
        .expect("spring answers");
    assert!(matches!(answered, CalendarResponse::Ok(_)), "{answered:?}");
    let posts: Vec<Value> = mock
        .proxy_bodies()
        .into_iter()
        .filter(|body| body.get("method").and_then(Value::as_str) == Some("POST"))
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["body"]["start"]["dateTime"], "2026-03-08T01:30:00.000");
    assert_eq!(posts[0]["body"]["end"]["dateTime"], "2026-03-08T03:30:00.000");
    assert_eq!(posts[0]["body"]["start"]["timeZone"], "America/New_York");
    let transaction = posts[0]["body"]["transactionId"]
        .as_str()
        .expect("transaction id");
    assert_eq!(transaction.len(), 64, "transactionId is the key hash");

    // Whole days post at local midnight (O3).
    let whole = CalendarOperation::CreateCalendarEvent {
        input: CreateEventInput {
            calendar: calendar_ref("my cal"),
            event: EventDraft {
                title: "Day".to_string(),
                timing: EventTiming {
                    all_day: true,
                    start: "2026-10-16".to_string(),
                    end: "2026-10-17".to_string(),
                    time_zone: "America/New_York".to_string(),
                },
                location: None,
                notes: None,
                recurrence: None,
            },
        },
    };
    let answered = provider
        .calendar(&connection("outlook"), &whole, "dst3", &context())
        .await
        .expect("whole day answers");
    assert!(matches!(answered, CalendarResponse::Ok(_)), "{answered:?}");
    let posts: Vec<Value> = mock
        .proxy_bodies()
        .into_iter()
        .filter(|body| body.get("method").and_then(Value::as_str) == Some("POST") && body.get("body").and_then(|b| b.get("isAllDay")) == Some(&Value::Bool(true)))
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["body"]["start"]["dateTime"], "2026-10-16T00:00:00");
    assert_eq!(posts[0]["body"]["end"]["dateTime"], "2026-10-17T00:00:00");

    // Zone mapping on read (O2): Berlin day rolls to the
    // next local date; the unknown zone keeps the instant.
    let list_events = CalendarOperation::ListCalendarEvents {
        input: ListEventsInput {
            calendar: calendar_ref("my cal"),
            window: rakazo_adapters::apps::composio::calendar::CalendarWindow {
                from: "2026-01-01T00:00:00Z".to_string(),
                to: "2026-02-01T00:00:00Z".to_string(),
            },
        },
    };
    let answered = provider
        .calendar(&connection("outlook"), &list_events, "read", &context())
        .await
        .expect("events answer");
    let CalendarResponse::Ok(CalendarData::Events { events, .. }) = &answered else {
        panic!("events expected: {answered:?}");
    };
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].start, "2026-01-16", "events: {events:?}");
    assert_eq!(events[0].time_zone.as_deref(), Some("Europe/Berlin"));
    assert_eq!(events[1].start, "2026-01-15T23:30:00.000Z");
    assert_eq!(events[1].time_zone.as_deref(), Some("Custom Zone"));
}
