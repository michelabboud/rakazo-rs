use super::*;
use futures_util::StreamExt;
use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

fn event(seq: i64, thread_id: &str, bot_id: &str) -> ProductEvent {
    ProductEvent {
        id: format!("evt_{seq}"),
        space_id: "space_1".to_owned(),
        thread_id: thread_id.to_owned(),
        bot_id: bot_id.to_owned(),
        seq,
        type_: ProductEventType::ThreadMessageCreated,
        run_id: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        payload: serde_json::json!({}),
    }
}

async fn seeded() -> Arc<InMemoryEventSource> {
    let source = Arc::new(InMemoryEventSource::new());
    for seq in [1, 2, 3] {
        source.publish(event(seq, "thread_1", "bot_1")).await;
    }
    source
}

#[test]
fn cursor_filter_replays_only_after_cursor_in_order() {
    let events = vec![
        event(3, "thread_1", "bot_1"),
        event(1, "thread_1", "bot_1"),
        event(2, "thread_1", "bot_1"),
    ];
    assert_eq!(
        events_after(events.clone(), -1)
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        events_after(events.clone(), 0)
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        events_after(events.clone(), 2)
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![3]
    );
    assert!(events_after(events, 3).is_empty());
}

#[test]
fn heartbeat_event_matches_ts_frame() {
    let heartbeat = heartbeat_event(
        "space_1",
        "thread_1",
        "bot_1",
        "2026-01-01T00:00:00.000Z".into(),
    );
    assert_eq!(heartbeat.id, "heartbeat");
    assert_eq!(heartbeat.seq, 0);
    assert_eq!(heartbeat.type_, ProductEventType::Heartbeat);
    assert_eq!(heartbeat.payload, serde_json::json!({}));
    let json = serde_json::to_string(&heartbeat).unwrap();
    assert!(json.contains("\"type\":\"heartbeat\""), "{json}");
    assert!(json.contains("\"seq\":0"), "{json}");
}

#[test]
fn target_requires_exactly_one_selector() {
    let none = SubscribeTarget::default();
    assert_eq!(
        none.validate_single(),
        Err(SubscribeError::BadRequest(
            "Provide exactly one of botId or groupId".to_owned()
        ))
    );
    let both = SubscribeTarget {
        bot_id: Some("bot_1".into()),
        group_id: Some("group_1".into()),
        thread_id: None,
    };
    assert!(both.validate_single().is_err());
    let bot = SubscribeTarget {
        bot_id: Some("bot_1".into()),
        group_id: None,
        thread_id: None,
    };
    assert_eq!(bot.validate_single(), Ok(()));
}

#[test]
fn production_constants_match_ts() {
    assert_eq!(HEARTBEAT_MS, 20_000);
    assert_eq!(SESSION_RECHECK_MS, 10_000);
    // Two heartbeats must fit inside the client's 45s idle timeout.
    const { assert!(2 * HEARTBEAT_MS < 45_000) }
}

async fn spawn(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, handle)
}

async fn read_for(addr: SocketAddr, request: &str, wait: Duration) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = vec![0u8; 8192];
    let mut received = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => received.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

fn post_request(body: &str) -> String {
    format!(
        "POST /rpc/threads/subscribe HTTP/1.1\r\nhost: localhost\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

#[tokio::test]
async fn sse_framing_and_cursor_replay_over_http() {
    let source = seeded().await;
    let state =
        ThreadsStreamState::new(source).with_heartbeat_interval(Duration::from_secs(60));
    let (addr, server) = spawn(threads_subscribe_router(state)).await;

    let body = read_for(
        addr,
        &post_request(r#"{"botId":"bot_1","cursor":1}"#),
        Duration::from_millis(400),
    )
    .await;
    assert!(body.contains("text/event-stream"), "{body}");
    assert!(body.contains("id: 2"), "{body}");
    assert!(body.contains(r#""seq":2"#), "{body}");
    assert!(body.contains(r#""seq":3"#), "{body}");
    assert!(!body.contains(r#""seq":1"#), "{body}");
    assert!(
        body.contains(r#""type":"thread.message.created""#),
        "{body}"
    );

    // Query cursor form replays the same tail.
    let get = "GET /rpc/threads/subscribe?botId=bot_1&cursor=2 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
    let body = read_for(addr, get, Duration::from_millis(400)).await;
    assert!(body.contains(r#""seq":3"#), "{body}");
    assert!(!body.contains(r#""seq":2"#), "{body}");

    server.abort();
}

#[tokio::test]
async fn heartbeat_frames_and_live_publish_over_http() {
    let source = seeded().await;
    let live_source = Arc::clone(&source);
    let state =
        ThreadsStreamState::new(source).with_heartbeat_interval(Duration::from_millis(40));
    let (addr, server) = spawn(threads_subscribe_router(state)).await;

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        live_source.publish(event(4, "thread_1", "bot_1")).await;
    });

    let get = "GET /rpc/threads/subscribe?threadId=thread_1&cursor=3 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
    let body = read_for(addr, get, Duration::from_millis(500)).await;
    // SSE heartbeat comment line plus the TS heartbeat ProductEvent.
    assert!(body.contains(": heartbeat"), "{body}");
    assert!(body.contains(r#""id":"heartbeat""#), "{body}");
    assert!(body.contains(r#""type":"heartbeat""#), "{body}");
    assert!(body.contains(r#""seq":0"#), "{body}");
    // Live publish after connect is delivered past the cursor.
    assert!(body.contains(r#""seq":4"#), "{body}");

    server.abort();
}

#[tokio::test]
async fn unknown_thread_and_bad_cursor_are_refused_before_streaming() {
    let source = seeded().await;
    let state = ThreadsStreamState::new(source);
    let (addr, server) = spawn(threads_subscribe_router(state)).await;

    let body = read_for(
        addr,
        &post_request(r#"{"botId":"bot_missing","cursor":-1}"#),
        Duration::from_millis(300),
    )
    .await;
    assert!(body.contains("404"), "{body}");
    assert!(body.contains("NOT_FOUND"), "{body}");

    let body = read_for(
        addr,
        &post_request(r#"{"botId":"bot_1","cursor":-2}"#),
        Duration::from_millis(300),
    )
    .await;
    assert!(body.contains("400"), "{body}");
    assert!(body.contains("BAD_REQUEST"), "{body}");

    let body = read_for(
        addr,
        &post_request(r#"{"cursor":-1}"#),
        Duration::from_millis(300),
    )
    .await;
    assert!(body.contains("400"), "{body}");

    server.abort();
}

#[tokio::test]
async fn revoked_session_ends_stream_at_recheck() {
    let source = Arc::new(InMemoryEventSource::new());
    let state = ThreadsStreamState::new(
        Arc::clone(&source) as Arc<dyn EventSource>,
    )
    .with_heartbeat_interval(Duration::from_millis(30))
        .with_session_recheck_interval(Duration::from_millis(10))
        .with_still_authorized(Arc::new(|| Box::pin(async { false })));
    let resolved = ResolvedThread {
        thread_id: "thread_1".to_owned(),
        bot_id: "bot_1".to_owned(),
        space_id: "space_1".to_owned(),
    };
    let mut stream = Box::pin(
        follow_stream(state.clone(), resolved.clone(), -1, None)
            .await
            .unwrap(),
    );
    // No frame is yielded once the re-check fails (TS throws
    // UNAUTHORIZED out of withHeartbeats, ending the iteration).
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert!(matches!(first, Ok(None)), "stream ended on revocation");

    // An authorized session instead yields the heartbeat frame.
    let state = ThreadsStreamState::new(source)
        .with_heartbeat_interval(Duration::from_millis(10))
        .with_still_authorized(Arc::new(|| Box::pin(async { true })));
    let mut stream = Box::pin(
        follow_stream(state.clone(), resolved.clone(), -1, None)
            .await
            .unwrap(),
    );
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert!(matches!(first, Ok(Some(Ok(_)))), "heartbeat frame yielded");
}

struct WakeReplay {
    wakes: broadcast::Sender<()>,
    next_cursor: std::sync::atomic::AtomicI64,
}

impl EventSource for WakeReplay {
    fn subscribe<'a>(
        &'a self,
        _: Option<&'a Actor>,
        thread_id: &'a str,
        _: i64,
    ) -> SourceFuture<'a, Result<(EventBatch, SubscribeFeed), SubscribeError>> {
        Box::pin(async move {
            Ok((
                EventBatch {
                    events: vec![event(1, thread_id, "bot")],
                    scanned_through: 2,
                },
                SubscribeFeed::Wake(self.wakes.subscribe()),
            ))
        })
    }

    fn events_after<'a>(
        &'a self,
        _: Option<&'a Actor>,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, Result<EventBatch, SubscribeError>> {
        Box::pin(async move {
            let expected = self
                .next_cursor
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(cursor, expected);
            match cursor {
                2 => {
                    self.wakes.send(()).unwrap();
                    Ok(EventBatch {
                        events: Vec::new(),
                        scanned_through: 3,
                    })
                }
                3 => Ok(EventBatch {
                    events: vec![event(4, thread_id, "bot")],
                    scanned_through: 4,
                }),
                4 => Err(SubscribeError::StorageUnavailable),
                other => panic!("unexpected replay cursor {other}"),
            }
        })
    }
}

#[tokio::test]
async fn follow_advances_across_skipped_rows_and_returns_a_retryable_error() {
    let (wakes, _) = broadcast::channel(8);
    let state = ThreadsStreamState::new(Arc::new(WakeReplay {
        wakes: wakes.clone(),
        next_cursor: std::sync::atomic::AtomicI64::new(2),
    }));
    let resolved = ResolvedThread {
        thread_id: "thread".into(),
        space_id: "space".into(),
        bot_id: "bot".into(),
    };
    let follow = follow_stream(state, resolved, -1, None).await.unwrap();
    tokio::pin!(follow);
    assert!(matches!(follow.next().await, Some(Ok(_))));
    wakes.send(()).unwrap();
    assert!(matches!(follow.next().await, Some(Ok(_))));
    wakes.send(()).unwrap();
    assert!(matches!(
        follow.next().await,
        Some(Err(SubscribeError::StorageUnavailable))
    ));
    assert!(follow.next().await.is_none());
}
