//! Hub behavior over fake sockets and a fake store: replacement,
//! revocation, frame flow and cancel, heartbeat drops, the
//! revoked-during-record close, and shutdown.

use super::*;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct FakeStore {
    connections: Mutex<HashMap<String, (String, String)>>,
    sessions: Mutex<HashMap<String, DeviceSession>>,
    forgotten: Mutex<Vec<String>>,
    revoke_on_record: Mutex<Option<String>>,
    signed_out: Mutex<HashSet<String>>,
}

impl FakeStore {
    fn session(&self, id: &str, user: &str) -> DeviceSession {
        DeviceSession {
            id: id.to_string(),
            user_id: user.to_string(),
            revoked_at: None,
            revoked_by: None,
            session_id: Some("sess-1".to_string()),
        }
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl DeviceStore for FakeStore {
    fn record_connection<'a>(
        &'a self,
        device_id: &'a str,
        connection_id: &'a str,
        address: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.connections.lock().unwrap().insert(
                device_id.to_string(),
                (connection_id.to_string(), address.to_string()),
            );
            let mut sessions = self.sessions.lock().unwrap();
            let entry = sessions
                .entry(device_id.to_string())
                .or_insert_with(|| self.session(device_id, "user-1"));
            if let Some(by) = self.revoke_on_record.lock().unwrap().clone() {
                entry.revoked_at = Some(
                    chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                );
                entry.revoked_by = Some(by);
            }
            Ok(())
        })
    }

    fn forget_connection<'a>(
        &'a self,
        connection_id: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.forgotten
                .lock()
                .unwrap()
                .push(connection_id.to_string());
            self.connections
                .lock()
                .unwrap()
                .retain(|_, (conn, _)| conn != connection_id);
            Ok(())
        })
    }

    fn forget_connections<'a>(
        &'a self,
        connection_ids: &'a [String],
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            for id in connection_ids {
                self.forgotten.lock().unwrap().push(id.clone());
            }
            let drop: HashSet<&str> = connection_ids.iter().map(String::as_str).collect();
            self.connections
                .lock()
                .unwrap()
                .retain(|_, (conn, _)| !drop.contains(conn.as_str()));
            Ok(())
        })
    }

    fn refresh_connections<'a>(
        &'a self,
        live: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<Vec<DeviceSession>, String>> {
        Box::pin(async move {
            let sessions = self.sessions.lock().unwrap();
            Ok(live
                .iter()
                .filter_map(|(device, _)| sessions.get(device).cloned())
                .collect())
        })
    }

    fn connection_session<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<DeviceSession>, String>> {
        Box::pin(async move { Ok(self.sessions.lock().unwrap().get(device_id).cloned()) })
    }

    fn revoke_signed_out<'a>(
        &'a self,
        devices: &'a [DeviceRef],
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let signed_out = self.signed_out.lock().unwrap();
            let mut sessions = self.sessions.lock().unwrap();
            let mut revoked = Vec::new();
            for device in devices {
                if signed_out.contains(&device.id)
                    && let Some(session) = sessions.get_mut(&device.id)
                {
                    session.revoked_at = Some(
                        chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                    );
                    session.revoked_by = Some("session".to_string());
                    revoked.push(device.id.clone());
                }
            }
            Ok(revoked)
        })
    }

    fn route<'a>(
        &'a self,
        user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<RouteRow>, String>> {
        Box::pin(async move {
            let connections = self.connections.lock().unwrap();
            let sessions = self.sessions.lock().unwrap();
            let mut rows: Vec<_> = connections
                .iter()
                .filter(|(device, _)| {
                    device_id.is_none_or(|want| *device == want)
                        && sessions
                            .get(*device)
                            .is_some_and(|s| s.user_id == user_id && s.revoked_at.is_none())
                })
                .collect();
            rows.sort_by(|a, b| a.0.cmp(b.0));
            Ok(rows.first().map(|(device, (conn, address))| RouteRow {
                device_id: (*device).clone(),
                connection_id: conn.clone(),
                address: address.clone(),
                name: "Mac".to_string(),
                platform: "darwin".to_string(),
            }))
        })
    }

    fn connection_for<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ConnectionRow>, String>> {
        Box::pin(async move {
            Ok(self
                .connections
                .lock()
                .unwrap()
                .get(device_id)
                .map(|(conn, address)| ConnectionRow {
                    device_id: device_id.to_string(),
                    connection_id: conn.clone(),
                    address: address.clone(),
                }))
        })
    }

    fn live_computers<'a>(
        &'a self,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LiveComputerRow>, String>> {
        Box::pin(async move {
            let connections = self.connections.lock().unwrap();
            let sessions = self.sessions.lock().unwrap();
            Ok(sessions
                .values()
                .filter(|s| s.user_id == user_id && s.revoked_at.is_none())
                .map(|s| LiveComputerRow {
                    device_id: s.id.clone(),
                    name: "Mac".to_string(),
                    platform: "darwin".to_string(),
                    connected: connections.contains_key(&s.id),
                })
                .collect())
        })
    }

    fn paired_since<'a>(
        &'a self,
        _user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<NaiveDateTime>, String>> {
        Box::pin(async move { Ok(None) })
    }

    fn unrevoked_devices<'a>(
        &'a self,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ReleaseRow>, String>> {
        Box::pin(async move {
            let sessions = self.sessions.lock().unwrap();
            Ok(sessions
                .values()
                .filter(|s| s.user_id == user_id && s.revoked_at.is_none())
                .map(|s| ReleaseRow {
                    device: s.as_ref(),
                    kind: "computer".to_string(),
                })
                .collect())
        })
    }
}

#[derive(Default, Clone)]
struct SentLog {
    texts: Arc<std::sync::Mutex<Vec<String>>>,
    closes: Arc<std::sync::Mutex<Vec<(u16, String)>>>,
    pings: Arc<std::sync::atomic::AtomicUsize>,
    terminated: Arc<AtomicBool>,
}

struct FakeWriter(SentLog);

impl SocketWriter for FakeWriter {
    fn send_text(
        &mut self,
        text: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let log = self.0.clone();
        Box::pin(async move {
            log.texts.lock().unwrap().push(text);
            Ok(())
        })
    }
    fn ping(&mut self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let log = self.0.clone();
        Box::pin(async move {
            log.pings.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
    fn close(&mut self, code: u16, reason: &str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let log = self.0.clone();
        let reason = reason.to_string();
        Box::pin(async move {
            log.closes.lock().unwrap().push((code, reason));
        })
    }
    fn terminate(&mut self) {
        self.0.terminated.store(true, Ordering::SeqCst);
    }
}

struct FakeReader {
    rx: mpsc::UnboundedReceiver<Option<Result<SocketEvent, String>>>,
}

impl SocketReader for FakeReader {
    fn next_event(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Option<Result<SocketEvent, String>>> + Send + '_>> {
        Box::pin(async move { self.rx.recv().await.flatten() })
    }
}

fn device(id: &str) -> AuthenticatedDevice {
    AuthenticatedDevice {
        id: id.to_string(),
        user_id: "user-1".to_string(),
        name: "Mac".to_string(),
        platform: "darwin".to_string(),
    }
}

fn request() -> HostComputerRequest {
    serde_json::from_str(r#"{"method":"provision","botId":"b1"}"#).unwrap()
}

struct Rig {
    hub: Arc<DeviceHub>,
    store: Arc<FakeStore>,
}

fn rig() -> Rig {
    let store = Arc::new(FakeStore::default());
    let hub = DeviceHub::new(
        store.clone(),
        "http://127.0.0.1:3100".to_string(),
        Duration::from_secs(3600),
    );
    Rig { hub, store }
}

impl Rig {
    async fn attach_with(
        &self,
        id: &str,
    ) -> (
        String,
        SentLog,
        mpsc::UnboundedSender<Option<Result<SocketEvent, String>>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let log = SentLog::default();
        let conn = self
            .hub
            .attach(
                device(id),
                Box::new(FakeWriter(log.clone())),
                Box::new(FakeReader { rx }),
            )
            .await
            .unwrap();
        (conn, log, tx)
    }
}

async fn until(mut check: impl FnMut() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition never became true");
}

#[tokio::test]
async fn attach_records_then_replacement_closes_first_and_forgets_it() {
    let rig = rig();
    let (conn1, log1, _in1) = rig.attach_with("dev-1").await;
    assert_eq!(
        rig.store
            .connections
            .lock()
            .unwrap()
            .get("dev-1")
            .unwrap()
            .0,
        conn1
    );
    let (conn2, _log2, _in2) = rig.attach_with("dev-1").await;
    assert_ne!(conn1, conn2);
    assert_eq!(
        log1.closes.lock().unwrap().clone(),
        vec![(4000, "Replaced".to_string())]
    );
    until(|| rig.store.forgotten.lock().unwrap().contains(&conn1)).await;
    // The late forget of the first connection must not remove the
    // second one's row (C9 is by connection id).
    assert_eq!(
        rig.store
            .connections
            .lock()
            .unwrap()
            .get("dev-1")
            .unwrap()
            .0,
        conn2
    );
}

#[tokio::test]
async fn disconnect_tells_the_device_and_fails_requests() {
    let rig = rig();
    let (conn, log, _incoming) = rig.attach_with("dev-1").await;
    let route = UserDeviceRoute {
        device_id: "dev-1".to_string(),
        user_id: "user-1".to_string(),
        connection_id: conn,
    };
    let mut frames = rig.hub.frames(&route, &request()).await.unwrap();
    let sent = log.texts.lock().unwrap().clone();
    assert!(
        sent.iter().any(|t| t.contains(r#""type":"request""#)),
        "{sent:?}"
    );
    let closed = rig
        .hub
        .disconnect("dev-1", Some(RevokeReason::SessionEnded))
        .await;
    assert!(closed.is_some());
    let sent = log.texts.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|t| t == r#"{"type":"revoked","reason":"session-ended"}"#),
        "{sent:?}"
    );
    assert_eq!(
        log.closes.lock().unwrap().clone(),
        vec![(4001, "Revoked".to_string())]
    );
    match futures_util::StreamExt::next(&mut frames).await {
        Some(Err(message)) => assert_eq!(message, REVOKED_MESSAGE),
        other => panic!("expected revocation failure, got {other:?}"),
    }
    until(|| !rig.store.forgotten.lock().unwrap().is_empty()).await;
}

#[tokio::test]
async fn frames_flow_and_drop_sends_cancel() {
    let rig = rig();
    let (conn, log, incoming) = rig.attach_with("dev-1").await;
    let route = UserDeviceRoute {
        device_id: "dev-1".to_string(),
        user_id: "user-1".to_string(),
        connection_id: conn,
    };
    let mut frames = rig.hub.frames(&route, &request()).await.unwrap();
    let sent = log.texts.lock().unwrap().clone();
    let request_text = sent
        .iter()
        .find(|t| t.contains(r#""type":"request""#))
        .unwrap()
        .clone();
    let id = serde_json::from_str::<serde_json::Value>(&request_text).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    incoming
        .send(Some(Ok(SocketEvent::Message(format!(
            r#"{{"type":"frame","id":"{id}","frame":{{"value":7}}}}"#
        )))))
        .unwrap();
    let frame = futures_util::StreamExt::next(&mut frames)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame, serde_json::json!({"value": 7}));
    drop(frames);
    until(|| {
        log.texts
            .lock()
            .unwrap()
            .iter()
            .any(|t| t == &format!(r#"{{"type":"cancel","id":"{id}"}}"#))
    })
    .await;
}

#[tokio::test]
async fn heartbeat_drops_after_a_missed_pong() {
    let rig = rig();
    let (_conn, log, _incoming) = rig.attach_with("dev-1").await;
    heartbeat_once(&rig.hub).await;
    assert_eq!(log.pings.load(Ordering::SeqCst), 1);
    assert!(rig.hub.holds(&UserDeviceRoute {
        device_id: "dev-1".to_string(),
        user_id: "user-1".to_string(),
        connection_id: _conn.clone(),
    }));
    heartbeat_once(&rig.hub).await;
    assert!(!rig.hub.holds(&UserDeviceRoute {
        device_id: "dev-1".to_string(),
        user_id: "user-1".to_string(),
        connection_id: _conn,
    }));
    assert!(log.terminated.load(Ordering::SeqCst));
}

#[tokio::test]
async fn revoked_during_record_closes_on_attach() {
    let rig = rig();
    *rig.store.revoke_on_record.lock().unwrap() = Some("session".to_string());
    let (_conn, log, _incoming) = rig.attach_with("dev-1").await;
    let sent = log.texts.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|t| t == r#"{"type":"revoked","reason":"session-ended"}"#),
        "{sent:?}"
    );
    assert_eq!(
        log.closes.lock().unwrap().clone(),
        vec![(4001, "Revoked".to_string())]
    );
}

#[tokio::test]
async fn close_sends_1001_and_forgets_rows() {
    let rig = rig();
    let (conn, log, _incoming) = rig.attach_with("dev-1").await;
    rig.hub.close().await;
    assert_eq!(
        log.closes.lock().unwrap().clone(),
        vec![(1001, "Server restarting".to_string())]
    );
    assert!(rig.store.connections.lock().unwrap().is_empty());
    assert!(rig.store.forgotten.lock().unwrap().contains(&conn));
}
