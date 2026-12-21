//! `notifications/subscribe` over PostgreSQL (MSG-24): the
//! stream that tells an open app what to read again, and
//! carries chat alerts. TS source: `account.ts` subscribe
//! handler over `chat-alerts.ts`, `roster-changes.ts`,
//! `organization-changes.ts` and `space-changes.ts`, on the
//! shared `Realtime` listener, with heartbeats and session
//! rechecks as in `threads/subscribe`. Sources subscribe
//! first, then send their starting signal, so nothing falls
//! between. A source that fails to read holds 30 s (alerts
//! keep flowing) and then ends the stream; a failed alert
//! subscription would end it at once (the Rust subscription
//! cannot fail). Memory mode keeps the old fixed frames in
//! `rpc_mail2`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_contracts::threads::ChatAlert;
use rakazo_contracts::threads_rpc::{NotificationSubscribeEvent, NotificationSubscribeKind};
use rakazo_db::realtime::{Realtime, Subscription, follow_space_changes, load_roster_scope};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, ActorResolver, RequestAuthShape, still_authorized_probe};
use crate::threads_stream::{HEARTBEAT_MS, SESSION_RECHECK_MS};

/// TS `SIGNAL_FAILURE_HOLD_MS`: alerts keep flowing this long
/// past another source's failure before the stream ends.
const SIGNAL_FAILURE_HOLD_MS: u64 = 30_000;
/// TS `ROSTER_SIGNAL_SPACING_MS`.
const ROSTER_SIGNAL_SPACING_MS: u64 = 10_000;
/// TS sources' idle re-read cadence.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// TS `MAX_QUEUED_ALERTS`: a reader that is behind keeps the
/// newest alerts.
const MAX_QUEUED_ALERTS: usize = 20;

/// Handler state: the shared listener, the query pool, and
/// the stream cadences.
#[derive(Clone)]
pub struct NotificationsStreamState {
    realtime: Arc<Realtime>,
    pool: PgPool,
    heartbeat: Duration,
    session_recheck: Duration,
    hold: Duration,
    roster_spacing: Duration,
}

impl NotificationsStreamState {
    /// Production cadences (20s heartbeat, 10s recheck,
    /// 30s hold, 10s roster spacing).
    pub fn new(realtime: Arc<Realtime>, pool: PgPool) -> Self {
        Self::with_parts(
            realtime,
            pool,
            Duration::from_millis(HEARTBEAT_MS),
            Duration::from_millis(SESSION_RECHECK_MS),
            Duration::from_millis(SIGNAL_FAILURE_HOLD_MS),
            Duration::from_millis(ROSTER_SIGNAL_SPACING_MS),
        )
    }

    /// The shared listener (tests warm it before opening).
    pub fn realtime(&self) -> &Arc<Realtime> {
        &self.realtime
    }

    /// Explicit cadences (tests shrink them).
    pub fn with_parts(
        realtime: Arc<Realtime>,
        pool: PgPool,
        heartbeat: Duration,
        session_recheck: Duration,
        hold: Duration,
        roster_spacing: Duration,
    ) -> Self {
        Self {
            realtime,
            pool,
            heartbeat,
            session_recheck,
            hold,
            roster_spacing,
        }
    }
}

/// One frame of the merged stream.
#[derive(Debug, Clone)]
enum Frame {
    Heartbeat,
    Roster,
    Organizations,
    SpaceChange(SpaceChangeKind),
    Alert(ChatAlert),
}

fn kind_of(kind: SpaceChangeKind) -> NotificationSubscribeKind {
    match kind {
        SpaceChangeKind::ComputerUpdates => NotificationSubscribeKind::ComputerUpdates,
        SpaceChangeKind::BrowserRouting => NotificationSubscribeKind::BrowserRouting,
        SpaceChangeKind::Capabilities => NotificationSubscribeKind::Capabilities,
        SpaceChangeKind::DeploymentModel => NotificationSubscribeKind::DeploymentModel,
        SpaceChangeKind::BotTemplates => NotificationSubscribeKind::BotTemplates,
        SpaceChangeKind::Runs => NotificationSubscribeKind::Runs,
        SpaceChangeKind::Routines => NotificationSubscribeKind::Routines,
        SpaceChangeKind::Meetings => NotificationSubscribeKind::Meetings,
        SpaceChangeKind::Artifacts => NotificationSubscribeKind::Artifacts,
        SpaceChangeKind::Board => NotificationSubscribeKind::Board,
        SpaceChangeKind::MeetingCalendar => NotificationSubscribeKind::MeetingCalendar,
        SpaceChangeKind::Pages => NotificationSubscribeKind::Pages,
        SpaceChangeKind::Pins => NotificationSubscribeKind::Pins,
        SpaceChangeKind::Collections => NotificationSubscribeKind::Collections,
        SpaceChangeKind::Mail => NotificationSubscribeKind::Mail,
        SpaceChangeKind::NativeCalendar => NotificationSubscribeKind::NativeCalendar,
        SpaceChangeKind::Preferences => NotificationSubscribeKind::Preferences,
        SpaceChangeKind::Memory => NotificationSubscribeKind::Memory,
        SpaceChangeKind::MessagePins => NotificationSubscribeKind::MessagePins,
        SpaceChangeKind::Integrations => NotificationSubscribeKind::Integrations,
        SpaceChangeKind::Vault => NotificationSubscribeKind::Vault,
        SpaceChangeKind::DeviceWork => NotificationSubscribeKind::DeviceWork,
    }
}

fn frame_json(frame: &Frame) -> serde_json::Value {
    let event = match frame {
        Frame::Heartbeat => NotificationSubscribeEvent {
            type_: NotificationSubscribeKind::Heartbeat,
            alert: None,
        },
        Frame::Roster => NotificationSubscribeEvent {
            type_: NotificationSubscribeKind::Roster,
            alert: None,
        },
        Frame::Organizations => NotificationSubscribeEvent {
            type_: NotificationSubscribeKind::Organizations,
            alert: None,
        },
        Frame::SpaceChange(kind) => NotificationSubscribeEvent {
            type_: kind_of(*kind),
            alert: None,
        },
        Frame::Alert(alert) => NotificationSubscribeEvent {
            type_: NotificationSubscribeKind::Alert,
            alert: Some(alert.clone()),
        },
    };
    serde_json::to_value(event).unwrap_or(serde_json::Value::Null)
}

/// oRPC event-iterator SSE frame: `data: {"json": <event>}`.
fn sse_frame(frame: &Frame) -> axum::response::sse::Event {
    axum::response::sse::Event::default().data(json!({ "json": frame_json(frame) }).to_string())
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<Frame, ()>> + Send>>;
type SessionProbe = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

struct OutputState {
    merged: FrameStream,
    probe: Option<SessionProbe>,
    heartbeat: Duration,
    session_recheck: Duration,
    heartbeat_due: std::time::Instant,
    last_authorized: std::time::Instant,
}

async fn subscribe_handler(
    axum::extract::State(state): axum::extract::State<NotificationsStreamState>,
    actor: Option<Extension<ActorContext>>,
    resolver: Option<Extension<ActorResolver>>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(actor_ctx)) = actor else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "UNAUTHORIZED", "message": "Unauthorized", "status": 401 })),
        )
            .into_response();
    };
    let actor = actor_ctx.actor.clone();
    let probe: Option<SessionProbe> = resolver.map(|Extension(resolver)| {
        let probe = still_authorized_probe(
            resolver,
            RequestAuthShape::from_headers(&headers),
            actor.clone(),
        );
        Arc::new(probe) as SessionProbe
    });

    let sources = build_sources(&state, &actor_ctx);
    let merged: FrameStream = Box::pin(futures_util::stream::select_all(sources));
    let now = std::time::Instant::now();
    let output = OutputState {
        merged,
        probe,
        heartbeat: state.heartbeat,
        session_recheck: state.session_recheck,
        heartbeat_due: now + state.heartbeat,
        last_authorized: now,
    };
    let frames = futures_util::stream::unfold(output, |mut state| async move {
        loop {
            if let Some(probe) = &state.probe
                && state.last_authorized.elapsed() >= state.session_recheck
            {
                if !probe().await {
                    // The session ended: the stream ends (Z7).
                    return None;
                }
                state.last_authorized = std::time::Instant::now();
            }
            // Wake at the earlier of the heartbeat and the
            // next session recheck (TS `withHeartbeats`): a
            // revoked session ends an otherwise quiet stream
            // at the recheck, not at the next heartbeat.
            let mut wait = state
                .heartbeat_due
                .saturating_duration_since(std::time::Instant::now());
            if state.probe.is_some() {
                let recheck_due = state.last_authorized + state.session_recheck;
                wait = wait.min(recheck_due.saturating_duration_since(std::time::Instant::now()));
            }
            if wait.is_zero() {
                if state.heartbeat_due <= std::time::Instant::now() {
                    state.heartbeat_due = std::time::Instant::now() + state.heartbeat;
                    return Some((Ok(sse_frame(&Frame::Heartbeat)), state));
                }
                // Recheck boundary reached: loop to recheck.
                continue;
            }
            match tokio::time::timeout(wait, state.merged.next()).await {
                Err(_elapsed) => {
                    if state.heartbeat_due <= std::time::Instant::now() {
                        state.heartbeat_due = std::time::Instant::now() + state.heartbeat;
                        return Some((Ok(sse_frame(&Frame::Heartbeat)), state));
                    }
                    continue;
                }
                Ok(None) => return None,
                Ok(Some(Err(()))) => return None,
                Ok(Some(Ok(frame))) => {
                    state.heartbeat_due = std::time::Instant::now() + state.heartbeat;
                    return Some((Ok(sse_frame(&frame)), state));
                }
            }
        }
    });
    let frames: Pin<
        Box<dyn Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>> + Send>,
    > = Box::pin(frames);
    Sse::new(frames).into_response()
}

/// Builds every source the request's gates allow (Z12).
fn build_sources(state: &NotificationsStreamState, actor: &ActorContext) -> Vec<FrameStream> {
    let user_id = actor.actor.user_id.as_str().to_owned();
    let space_id = actor.actor.space_id.as_str().to_owned();
    let mut sources: Vec<FrameStream> = vec![
        alerts_source(Arc::clone(&state.realtime), &user_id, &space_id),
        roster_source(
            Arc::clone(&state.realtime),
            state.pool.clone(),
            &user_id,
            state.roster_spacing,
            state.hold,
        ),
        organizations_source(Arc::clone(&state.realtime), &user_id),
        space_source(Arc::clone(&state.realtime), &space_id, |kind| {
            !matches!(
                kind,
                SpaceChangeKind::MeetingCalendar
                    | SpaceChangeKind::NativeCalendar
                    | SpaceChangeKind::DeviceWork
                    | SpaceChangeKind::Pages
                    | SpaceChangeKind::DeploymentModel
                    | SpaceChangeKind::BotTemplates
                    | SpaceChangeKind::Preferences
                    | SpaceChangeKind::Vault
            )
        }),
    ];
    if meeting_calendar_configured() {
        let scope = meeting_calendar_scope(&space_id, &user_id);
        sources.push(space_source(Arc::clone(&state.realtime), &scope, |kind| {
            kind == SpaceChangeKind::MeetingCalendar
        }));
    }
    if let Some(session_id) = actor.native_session_id.as_deref() {
        let scope = native_calendar_scope(&space_id, &user_id, session_id);
        sources.push(space_source(Arc::clone(&state.realtime), &scope, |kind| {
            kind == SpaceChangeKind::NativeCalendar
        }));
        sources.push(space_source(
            Arc::clone(&state.realtime),
            &format!("device-work:{user_id}"),
            |kind| kind == SpaceChangeKind::DeviceWork,
        ));
    }
    sources.push(space_source(
        Arc::clone(&state.realtime),
        &format!("pages:{user_id}"),
        |kind| kind == SpaceChangeKind::Pages,
    ));
    sources.push(space_source(
        Arc::clone(&state.realtime),
        "deployment:model",
        |kind| {
            matches!(
                kind,
                SpaceChangeKind::DeploymentModel | SpaceChangeKind::BotTemplates
            )
        },
    ));
    sources.push(space_source(
        Arc::clone(&state.realtime),
        &format!("preferences:{user_id}"),
        |kind| matches!(kind, SpaceChangeKind::Preferences | SpaceChangeKind::Memory),
    ));
    if !credential_provider_origins_for(&user_id, &credential_origins_env()).is_empty() {
        sources.push(space_source(
            Arc::clone(&state.realtime),
            &format!("vault:{user_id}"),
            |kind| kind == SpaceChangeKind::Vault,
        ));
    }
    sources
}

/// The Postgres-backed subscribe router (POST and GET).
pub fn router_pg(realtime: Arc<Realtime>, pool: PgPool) -> Router {
    router_with_state(NotificationsStreamState::new(realtime, pool))
}

/// Builds the subscribe router over explicit state.
pub fn router_with_state(state: NotificationsStreamState) -> Router {
    Router::new()
        .route(
            "/rpc/notifications/subscribe",
            get(subscribe_handler).post(subscribe_handler),
        )
        .with_state(state)
}

/// Chat alerts for this space (Z8): payloads must parse as a
/// chat alert of this space; a reader that is behind keeps
/// the newest 20 (a pump task drains the subscription into
/// the capped queue so the newest are never dropped).
fn alerts_source(realtime: Arc<Realtime>, user_id: &str, space_id: &str) -> FrameStream {
    struct AlertState {
        subscription: Subscription,
        queue: VecDeque<ChatAlert>,
        space_id: String,
    }
    impl AlertState {
        fn offer(&mut self, payload: &str) {
            let Ok(alert) = serde_json::from_str::<ChatAlert>(payload) else {
                return;
            };
            if alert.space_id != self.space_id
                || alert.space_id.is_empty()
                || alert.bot_id.is_empty()
                || alert.thread_id.is_empty()
            {
                return;
            }
            self.queue.push_back(alert);
            while self.queue.len() > MAX_QUEUED_ALERTS {
                self.queue.pop_front();
            }
        }
    }
    let stream = futures_util::stream::unfold(
        AlertState {
            subscription: realtime.subscribe(&format!("chat-alerts:{user_id}")),
            queue: VecDeque::new(),
            space_id: space_id.to_owned(),
        },
        |mut state| async move {
            loop {
                while let Some((_topic, payload)) = state.subscription.try_recv() {
                    state.offer(&payload);
                }
                if let Some(alert) = state.queue.pop_front() {
                    return Some((Ok(Frame::Alert(alert)), state));
                }
                match state.subscription.recv().await {
                    None => return None,
                    Some((_topic, payload)) => state.offer(&payload),
                }
            }
        },
    );
    Box::pin(stream)
}

/// Roster signals (Z9): subscribe first, signal once, then
/// one per change at most every `spacing`; the topic list is
/// re-read after each wake and every idle minute. A failed
/// first read holds, then fails the stream (Z13); later
/// failures keep the watched set.
fn roster_source(
    realtime: Arc<Realtime>,
    pool: PgPool,
    user_id: &str,
    spacing: Duration,
    hold: Duration,
) -> FrameStream {
    #[derive(Clone, Copy)]
    enum Phase {
        Start,
        Signal,
        Settled,
        Failed,
        Done,
    }
    struct RosterState {
        realtime: Arc<Realtime>,
        pool: PgPool,
        user_id: String,
        spacing: Duration,
        hold: Duration,
        subs: HashMap<String, Subscription>,
        phase: Phase,
    }
    impl RosterState {
        async fn watch(&mut self) -> Result<(), String> {
            let scope = load_roster_scope(&self.pool, &self.user_id)
                .await
                .map_err(|error| error.to_string())?;
            let mut topics: Vec<String> = vec![format!("roster-user:{}", self.user_id)];
            topics.extend(
                scope
                    .space_ids
                    .iter()
                    .map(|id| format!("roster-space:{id}")),
            );
            topics.extend(scope.thread_ids.iter().map(|id| format!("thread:{id}")));
            self.subs.retain(|topic, _| topics.contains(topic));
            for topic in topics {
                self.subs
                    .entry(topic.clone())
                    .or_insert_with(|| self.realtime.subscribe(&topic));
            }
            Ok(())
        }
    }
    let initial = RosterState {
        realtime,
        pool,
        user_id: user_id.to_owned(),
        spacing,
        hold,
        subs: HashMap::new(),
        phase: Phase::Start,
    };
    let stream = futures_util::stream::unfold(initial, |mut state| async move {
        loop {
            match state.phase {
                Phase::Start => match state.watch().await {
                    Ok(()) => {
                        state.phase = Phase::Settled;
                        return Some((Ok(Frame::Roster), state));
                    }
                    Err(error) => {
                        tracing::warn!(class = "notification", error = %error, "roster scope read failed");
                        state.phase = Phase::Failed;
                    }
                },
                Phase::Failed => {
                    tokio::time::sleep(state.hold).await;
                    state.phase = Phase::Done;
                    return Some((Err(()), state));
                }
                Phase::Done => return None,
                Phase::Settled => {
                    // Wait for any watched payload, or the idle re-read.
                    let got = wait_any_payload(&mut state.subs, IDLE_RECHECK).await;
                    if !got {
                        if state.watch().await.is_err() {
                            tracing::warn!(class = "notification", "roster scope re-read failed");
                        }
                        continue;
                    }
                    if state.watch().await.is_err() {
                        tracing::warn!(class = "notification", "roster scope re-read failed");
                    }
                    state.phase = Phase::Signal;
                    return Some((Ok(Frame::Roster), state));
                }
                Phase::Signal => {
                    tokio::time::sleep(state.spacing).await;
                    state.phase = Phase::Settled;
                }
            }
        }
    });
    Box::pin(stream)
}

type RecvFuture<'a> = Pin<Box<dyn Future<Output = Option<(Arc<str>, Arc<str>)>> + Send + 'a>>;

async fn wait_any_payload(subs: &mut HashMap<String, Subscription>, timeout: Duration) -> bool {
    // One recv future per subscription; subscribe order does
    // not matter for a bare wake.
    let futures: Vec<RecvFuture<'_>> = subs
        .values_mut()
        .map(|subscription| Box::pin(async move { subscription.recv().await }) as RecvFuture<'_>)
        .collect();
    match tokio::time::timeout(timeout, futures_util::future::select_all(futures)).await {
        Ok(_) => true,
        Err(_elapsed) => false,
    }
}

/// Organization changes (Z10): one signal at the start, then
/// one per burst.
fn organizations_source(realtime: Arc<Realtime>, user_id: &str) -> FrameStream {
    struct OrgState {
        subscription: Subscription,
        started: bool,
    }
    let stream = futures_util::stream::unfold(
        OrgState {
            subscription: realtime.subscribe(&format!("organization-changes:{user_id}")),
            started: false,
        },
        |mut state| async move {
            if !state.started {
                state.started = true;
                return Some((Ok(Frame::Organizations), state));
            }
            loop {
                match tokio::time::timeout(IDLE_RECHECK, state.subscription.recv()).await {
                    Err(_elapsed) => continue,
                    Ok(None) => return None,
                    Ok(Some(_)) => {
                        while state.subscription.try_recv().is_some() {}
                        return Some((Ok(Frame::Organizations), state));
                    }
                }
            }
        },
    );
    Box::pin(stream)
}

/// One space-changes scope filtered to its kinds (Z11, Z12).
fn space_source<F>(realtime: Arc<Realtime>, scope: &str, keep: F) -> FrameStream
where
    F: Fn(SpaceChangeKind) -> bool + Send + 'static,
{
    let inner = follow_space_changes(&realtime, scope);
    struct SpaceState<F> {
        inner: Pin<Box<dyn Stream<Item = SpaceChangeKind> + Send>>,
        keep: F,
    }
    let stream = futures_util::stream::unfold(
        SpaceState {
            inner: Box::pin(inner),
            keep,
        },
        |mut state| async move {
            loop {
                match state.inner.next().await {
                    None => return None,
                    Some(kind) if (state.keep)(kind) => {
                        return Some((Ok(Frame::SpaceChange(kind)), state));
                    }
                    Some(_) => continue,
                }
            }
        },
    );
    Box::pin(stream)
}

/// `meeting-calendar:["<spaceId>","<userId>"]` (JSON without
/// spaces).
fn meeting_calendar_scope(space_id: &str, user_id: &str) -> String {
    format!(
        "meeting-calendar:{}",
        serde_json::to_string(&vec![space_id, user_id]).unwrap_or_default()
    )
}

/// `native-calendar:<hex SHA-256 of JSON [spaceId,userId,sessionId]>`.
fn native_calendar_scope(space_id: &str, user_id: &str, session_id: &str) -> String {
    let text = serde_json::to_string(&vec![space_id, user_id, session_id]).unwrap_or_default();
    let digest = Sha256::digest(text.as_bytes());
    format!(
        "native-calendar:{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

/// Calendar for meetings is configured when a meeting
/// provider is named (TS `configuredMeetingProviders`: no
/// `MEETING_PROVIDER` yields neither provider).
fn meeting_calendar_configured() -> bool {
    std::env::var("MEETING_PROVIDER")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn credential_origins_env() -> String {
    std::env::var("RAKAZO_CREDENTIAL_PROVIDER_ORIGINS").unwrap_or_default()
}

/// The origin as protocol and allowlist compare it: scheme,
/// lower-case host, non-default port, nothing else (TS
/// `canonicalProviderOrigin`).
fn canonical_provider_origin(text: &str) -> Option<String> {
    let (scheme, rest) = text.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if rest.contains('?') || rest.contains('#') {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    if !path.is_empty() && path != "/" {
        return None;
    }
    if authority.contains('@')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let default_port = if scheme == "http" { 80 } else { 443 };
    match port {
        Some(port) if port != default_port => Some(format!("{scheme}://{host}:{port}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal: [host]:port
        let (host, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            return Some((authority, None));
        }
        let port_text = tail.strip_prefix(':')?;
        if port_text.is_empty() {
            return Some((authority, None));
        }
        let port: u16 = port_text.parse().ok()?;
        let _ = host;
        return Some((authority, Some(port)));
    }
    match authority.rsplit_once(':') {
        Some((host, port_text)) => {
            if port_text.is_empty() {
                return Some((host, None));
            }
            if !port_text.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let port: u16 = port_text.parse().ok()?;
            Some((host, Some(port)))
        }
        None => Some((authority, None)),
    }
}

/// Providers the deployment names for this person (TS
/// `credentialProviderOriginsFor`): comma- or space-separated
/// `origin` or `origin@userId+userId` entries; unset hides
/// the feature.
fn credential_provider_origins_for(user_id: &str, value: &str) -> Vec<String> {
    let mut origins: Vec<String> = Vec::new();
    for entry in value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|e| !e.is_empty())
    {
        let at = entry.rfind('@').map(|at| at as i64);
        let scheme_at = entry.find("://").map(|at| at as i64).unwrap_or(-1);
        let bound = at.is_some_and(|at| at > scheme_at + 2);
        let origin_text = if bound {
            &entry[..at.unwrap() as usize]
        } else {
            entry
        };
        let Some(origin) = canonical_provider_origin(origin_text) else {
            tracing::warn!(class = "notification", "credential provider origin ignored");
            continue;
        };
        if bound
            && !entry[at.unwrap() as usize + 1..]
                .split('+')
                .any(|listed| listed == user_id)
        {
            continue;
        }
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    origins
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_origin_rules() {
        assert_eq!(
            canonical_provider_origin("HTTP://Example.COM:80/"),
            Some("http://example.com".to_owned())
        );
        assert_eq!(
            canonical_provider_origin("https://Example.com:8443"),
            Some("https://example.com:8443".to_owned())
        );
        assert_eq!(
            canonical_provider_origin("https://example.com:443/"),
            Some("https://example.com".to_owned())
        );
        assert_eq!(canonical_provider_origin("ftp://example.com/"), None);
        assert_eq!(canonical_provider_origin("https://user@example.com/"), None);
        assert_eq!(canonical_provider_origin("https://example.com/path"), None);
        assert_eq!(canonical_provider_origin("https://example.com/?x=1"), None);
        assert_eq!(canonical_provider_origin("not a url"), None);
        assert_eq!(canonical_provider_origin("https://"), None);
    }

    #[test]
    fn origins_for_user_filters_bound_entries() {
        let value = "https://a.example, https://b.example@alice+bob https://c.example@carol";
        assert_eq!(
            credential_provider_origins_for("alice", value),
            vec![
                "https://a.example".to_owned(),
                "https://b.example".to_owned()
            ]
        );
        assert_eq!(
            credential_provider_origins_for("carol", value),
            vec![
                "https://a.example".to_owned(),
                "https://c.example".to_owned()
            ]
        );
        assert!(credential_provider_origins_for("alice", "").is_empty());
        assert!(credential_provider_origins_for("alice", "garbage").is_empty());
    }

    #[test]
    fn scope_strings_match_their_sources() {
        assert_eq!(
            meeting_calendar_scope("sp1", "u1"),
            "meeting-calendar:[\"sp1\",\"u1\"]"
        );
        let digest = Sha256::digest(b"[\"sp1\",\"u1\",\"s1\"]");
        let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            native_calendar_scope("sp1", "u1", "s1"),
            format!("native-calendar:{expected}")
        );
    }
}
