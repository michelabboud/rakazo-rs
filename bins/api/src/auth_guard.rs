//! TS source: ~/projects/rakazo/apps/api/src/routes/context.ts (`signedIn`,
//! lines 695-704), ~/projects/rakazo/apps/api/src/auth/request-session.ts
//! (`requestSession`, lines 60-81), and
//! ~/projects/rakazo/apps/api/src/http/rpc-route.ts (context built at
//! lines 51-99; `cookieAuthenticated` at 113-116).
//! Sister template: hermes-daemon SSE handler shape only (no auth reuse).
//!
//! Behavior ported here:
//! - The actor is resolved from the session the request presents (session
//!   cookie or `Authorization: Bearer`) plus the `x-rakazo-space-id` header
//!   naming the space to act in. No session, or no membership in the named
//!   space, means no actor.
//! - `signedIn`: no actor -> 401 typed error (`UNAUTHORIZED`). A paused
//!   space -> `SPACE_PAUSED` 403 on every procedure except `spaces.list`,
//!   so a member can switch out of a paused space. When membership did not
//!   already report the pause (`spacePaused == None` here), the pause is
//!   re-read through the injected lookup (`assertSpaceNotPaused` in TS).
//! - Resolver outages ask the client to retry. Missing sessions and memberships
//!   are authorization failures.
//!
//! The live resolver in app.rs reads the same sessions the auth router issues.
//! The static resolver supplies actor contexts for tests and scripted runs.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use axum::{
    Json,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, StatusCode, Uri, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use rakazo_auth::{raw_token_from_bearer, raw_token_from_cookie};
use rakazo_contracts::ids::Actor;
use serde::Serialize;
use serde_json::json;

use crate::app::set_database_retry_after;

pub(crate) mod origins;
pub(crate) use origins::{DEFAULT_WEB_ORIGIN, NATIVE_ORIGIN_PREFIX, TrustedOrigins};

/// Header naming the space the actor acts in (web client sets it from the
/// selected space; TS `request-session.ts:63`, `rpc.ts` `withSpaceHeaders`).
pub const SPACE_ID_HEADER: &str = "x-rakazo-space-id";

/// Better Auth session cookie names (`(?:__Secure-)?better-auth.session_token`).
pub const SESSION_COOKIE_NAMES: [&str; 2] = [
    "better-auth.session_token",
    "__Secure-better-auth.session_token",
];

/// The signed-in user labs may carry (`request-session.ts:71-72`).
pub type UserLabs = Vec<String>;

/// What the guard needs from the signed-in session once membership resolves:
/// TS rpc context fields `actor`, `sessionId`, `spacePaused`, `userLabs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorContext {
    pub actor: Actor,
    pub session_id: Option<String>,
    /// `Some(true/false)` when membership already read the space row,
    /// `None` when it did not (TS `spacePaused?: boolean`): the guard must
    /// then re-read the pause instead of trusting a cached `false`.
    pub space_paused: Option<bool>,
    pub user_labs: UserLabs,
    /// Raw browser cookie header, only when no `Authorization` header was
    /// sent at all (TS rpc-route.ts:70).
    pub browser_session_cookie: Option<String>,
    /// Session id for native (non-browser) bearer calls from the
    /// `rakazo://` origin (TS rpc-route.ts:71-75).
    pub native_session_id: Option<String>,
}

/// The credential shape a request presents, before any session lookup:
/// the space header plus the cookie/Bearer pair the session read consumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestAuthShape {
    pub space_id_header: Option<String>,
    pub cookie_header: Option<String>,
    pub authorization_header: Option<String>,
    pub origin_header: Option<String>,
}

impl RequestAuthShape {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        Self {
            space_id_header: get(SPACE_ID_HEADER),
            cookie_header: get("cookie"),
            authorization_header: get("authorization"),
            origin_header: get("origin"),
        }
    }

    /// Trimmed non-empty `Authorization: Bearer <token>` value. The bearer
    /// plugin turns a signed bearer into the session cookie in TS; here the
    /// raw token is the presented credential the resolver verifies.
    pub fn bearer_token(&self) -> Option<&str> {
        self.authorization_header.as_deref().and_then(bearer_token)
    }

    /// Raw cookie value for the Better Auth session cookie, if present.
    /// Kept unsigned-raw: signature verification belongs to the session
    /// read behind the resolver, exactly as `getSession` owns it in TS.
    pub fn cookie_session_token(&self) -> Option<&str> {
        let cookie = self.cookie_header.as_deref()?;
        for part in cookie.split(';') {
            let Some((name, value)) = part.trim().split_once('=') else {
                continue;
            };
            if SESSION_COOKIE_NAMES.contains(&name.trim()) {
                let value = value.trim();
                return (!value.is_empty()).then_some(value);
            }
        }
        None
    }

    /// The one presented credential: bearer wins when both arrive, matching
    /// the bearer plugin's cookie conversion (TS request-session.ts:65).
    pub fn presented_credential(&self) -> Option<PresentedCredential<'_>> {
        if let Some(token) = self.bearer_token() {
            return Some(PresentedCredential::Bearer(token));
        }
        self.cookie_session_token().map(PresentedCredential::Cookie)
    }

    /// The presented credential resolved to its raw session token under
    /// the Better Auth signed-cookie scheme (`rakazo_auth::signed_cookie`,
    /// TS `withSignedSessionToken` + `bearer({requireSignature: true})`):
    /// signed values must verify against `secret`; a legacy raw cookie
    /// still resolves; a raw *bearer* does not (signature required).
    /// With no secret configured the presentation is used raw.
    pub fn presented_raw_token(&self, secret: Option<&str>) -> Option<String> {
        match self.presented_credential()? {
            PresentedCredential::Bearer(token) => raw_token_from_bearer(token, secret),
            PresentedCredential::Cookie(token) => raw_token_from_cookie(token, secret),
        }
    }

    /// True when the request sends cookies and no bearer token
    /// (TS `cookieAuthenticated`).
    pub fn cookie_authenticated(&self) -> bool {
        self.cookie_header.is_some() && self.bearer_token().is_none()
    }
}

fn bearer_token(authorization: &str) -> Option<&str> {
    let token = authorization.trim().strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

/// A presented session credential, still unverified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentedCredential<'a> {
    Bearer(&'a str),
    Cookie(&'a str),
}

impl PresentedCredential<'_> {
    pub fn token(&self) -> &str {
        match self {
            Self::Bearer(token) | Self::Cookie(token) => token,
        }
    }

    /// Resolve to the raw session token (see
    /// [`RequestAuthShape::presented_raw_token`]).
    pub fn raw_token(&self, secret: Option<&str>) -> Option<String> {
        match self {
            Self::Bearer(token) => raw_token_from_bearer(token, secret),
            Self::Cookie(token) => raw_token_from_cookie(token, secret),
        }
    }
}

/// Typed guard refusal, answered in the oRPC/ClientError wire shape:
/// `{"code": ..., "message": ..., "status": ...}`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthGuardError {
    /// TS `new ORPCError("UNAUTHORIZED")` in `signedIn`: no actor.
    #[error("Unauthorized")]
    Unauthorized,
    /// TS `SpacePausedError` (db spaces.ts:16-21): kind FORBIDDEN, stable
    /// code `SPACE_PAUSED`, message "This space is paused".
    #[error("This space is paused")]
    SpacePaused,
    #[error("Service Unavailable")]
    StorageUnavailable,
    #[error("Authentication lookup failed")]
    Internal,
}

impl AuthGuardError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::SpacePaused => StatusCode::FORBIDDEN,
            Self::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Stable machine code a client switches on (`ClientError.code`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized => "UNAUTHORIZED",
            Self::SpacePaused => "SPACE_PAUSED",
            Self::StorageUnavailable => "SERVICE_UNAVAILABLE",
            Self::Internal => "INTERNAL",
        }
    }

    pub fn message(&self) -> String {
        self.to_string()
    }

    fn body(&self) -> AuthGuardErrorBody<'_> {
        AuthGuardErrorBody {
            code: self.code(),
            message: self.message(),
            status: self.status().as_u16(),
        }
    }

    fn respond(&self, body: impl IntoResponse) -> Response {
        let mut response = (self.status(), body).into_response();
        if *self == Self::StorageUnavailable {
            set_database_retry_after(response.headers_mut());
        }
        response
    }
}

#[derive(Serialize)]
struct AuthGuardErrorBody<'a> {
    code: &'a str,
    message: String,
    status: u16,
}

impl IntoResponse for AuthGuardError {
    fn into_response(self) -> Response {
        self.respond(Json(self.body()))
    }
}

/// Resolves the presented shape to an actor context: `Ok(None)` is "no
/// actor" (no session, or no membership in the named space), `Err` is a
/// lookup failure. This is the seam the real session+membership read
/// (Better Auth `getSession` + `requireMembershipStatus`) plugs into.
pub type ActorResolverFuture =
    Pin<Box<dyn Future<Output = Result<Option<ActorContext>, AuthGuardError>> + Send>>;

/// Cloneable resolver handle for Axum state.
#[derive(Clone)]
pub struct ActorResolver(Arc<dyn Fn(RequestAuthShape) -> ActorResolverFuture + Send + Sync>);

impl ActorResolver {
    pub fn from_fn<F, Fut>(resolve: F) -> Self
    where
        F: Fn(RequestAuthShape) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<ActorContext>, AuthGuardError>> + Send + 'static,
    {
        Self(Arc::new(move |shape| Box::pin(resolve(shape))))
    }

    /// Always "no actor": every guarded procedure answers 401.
    pub fn none() -> Self {
        Self::from_fn(|_| async { Ok(None) })
    }

    /// Resolve one presented shape (the export route's own session
    /// read; the guard middleware calls the same fn directly).
    pub(crate) async fn resolve(
        &self,
        shape: RequestAuthShape,
    ) -> Result<Option<ActorContext>, AuthGuardError> {
        (self.0)(shape).await
    }

    /// In-memory resolver for tests and scripted runs, keyed by the raw
    /// presented credential (bearer token or session cookie value). A
    /// `x-rakazo-space-id` naming a different space than the mapped actor's
    /// resolves to no actor, mirroring the membership miss in TS. The
    /// cookie/native fields are filled from the shape by the guard.
    pub fn static_map(actors: HashMap<String, ActorContext>) -> Self {
        let actors = Arc::new(actors);
        Self::from_fn(move |shape: RequestAuthShape| {
            let actors = Arc::clone(&actors);
            async move {
                let Some(credential) = shape.presented_credential() else {
                    return Ok(None);
                };
                let Some(context) = actors.get(credential.token()) else {
                    return Ok(None);
                };
                if let Some(requested) = shape.space_id_header.as_deref().filter(|s| !s.is_empty())
                    && requested != context.actor.space_id.as_str()
                {
                    return Ok(None);
                }
                Ok(Some(context.clone()))
            }
        })
    }

    /// Secret-aware twin of [`ActorResolver::static_map`]: map keys are
    /// raw session tokens, and the presented credential is first resolved
    /// through the signed-cookie scheme (signed cookie/bearer verify,
    /// legacy raw cookie passes, raw bearer and tampered values refuse).
    pub fn static_map_signed(actors: HashMap<String, ActorContext>, secret: String) -> Self {
        let actors = Arc::new(actors);
        Self::from_fn(move |shape: RequestAuthShape| {
            let actors = Arc::clone(&actors);
            let secret = secret.clone();
            async move {
                let Some(raw) = shape.presented_raw_token(Some(&secret)) else {
                    return Ok(None);
                };
                let Some(context) = actors.get(&raw) else {
                    return Ok(None);
                };
                if let Some(requested) = shape.space_id_header.as_deref().filter(|s| !s.is_empty())
                    && requested != context.actor.space_id.as_str()
                {
                    return Ok(None);
                }
                Ok(Some(context.clone()))
            }
        })
    }
}

/// Re-reads whether a space is paused when membership did not report it
/// (TS `assertSpaceNotPaused` / `spacePaused`; a missing space is not
/// paused). `None` in the guard means no database is wired, so nothing is
/// paused: scripted runs and unit tests only.
pub type SpacePausedLookup = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The dotted procedure path used by the TypeScript signed-in middleware.
pub fn procedure_path_from_uri(uri: &Uri) -> String {
    let path = uri.path().trim_start_matches('/');
    path.strip_prefix("rpc/").unwrap_or(path).replace('/', ".")
}

/// The `signedIn` decision itself (TS context.ts:695-704), without I/O
/// beyond the injected pause re-read.
pub fn check_signed_in(
    actor: Option<&ActorContext>,
    procedure_path: &str,
    space_paused_lookup: Option<&SpacePausedLookup>,
) -> Result<(), AuthGuardError> {
    let Some(context) = actor else {
        return Err(AuthGuardError::Unauthorized);
    };
    // Listing their spaces stays open, so a member can switch out of a
    // paused one.
    if procedure_path != "spaces.list" {
        match context.space_paused {
            Some(true) => return Err(AuthGuardError::SpacePaused),
            Some(false) => {}
            None => {
                let paused = space_paused_lookup
                    .map(|lookup| lookup(context.actor.space_id.as_str()))
                    .unwrap_or(false);
                if paused {
                    return Err(AuthGuardError::SpacePaused);
                }
            }
        }
    }
    Ok(())
}

/// Axum state for [`signed_in_guard`].
#[derive(Clone)]
pub struct SignedInGuard {
    pub resolver: ActorResolver,
    pub space_paused_lookup: Option<SpacePausedLookup>,
}

impl SignedInGuard {
    pub fn new(resolver: ActorResolver) -> Self {
        Self {
            resolver,
            space_paused_lookup: None,
        }
    }

    pub fn with_paused_lookup(resolver: ActorResolver, lookup: SpacePausedLookup) -> Self {
        Self {
            resolver,
            space_paused_lookup: Some(lookup),
        }
    }
}

/// Fills the rpc-route context fields derivable from the shape alone
/// (TS rpc-route.ts:70-75), when the resolver left them unset.
fn fill_shape_fields(context: &mut ActorContext, shape: &RequestAuthShape) {
    if context.browser_session_cookie.is_none() && shape.authorization_header.is_none() {
        context.browser_session_cookie = shape.cookie_header.clone();
    }
    if context.native_session_id.is_none()
        && shape.origin_header.as_deref() == Some("rakazo://")
        && shape.bearer_token().is_some()
    {
        context.native_session_id = context.session_id.clone();
    }
}

/// `signedIn` as Axum middleware: resolve the actor from the presented
/// shape, apply [`check_signed_in`], and on success insert the
/// [`ActorContext`] as a request extension for handlers (the Rust twin of
/// the TS tenant-scoped `next({ context: { actor } })`). Mount with
/// `axum::middleware::from_fn_with_state(guard, signed_in_guard)`.
pub async fn signed_in_guard(
    State(guard): State<SignedInGuard>,
    mut request: Request,
    next: Next,
) -> Result<Response, AuthGuardError> {
    let shape = RequestAuthShape::from_headers(request.headers());
    let procedure = procedure_path_from_uri(request.uri());
    let mut resolved = guard.resolver.0(shape.clone()).await?;
    if let Some(context) = resolved.as_mut() {
        fill_shape_fields(context, &shape);
    }
    check_signed_in(
        resolved.as_ref(),
        &procedure,
        guard.space_paused_lookup.as_ref(),
    )?;
    // `check_signed_in` passed, so an actor exists.
    let context = resolved.expect("actor present after signedIn check");
    request.extensions_mut().insert(context);
    Ok(next.run(request).await)
}

/// Mounted non-RPC route exemptions as (methods, patterns, reason).
pub const NON_RPC_SESSION_EXEMPTIONS: &[(&[&str], &[&str], &str)] = &[
    (&["GET", "HEAD"], &["/health", "/ready"], "Service probes run before sign-in"),
    (&["GET", "HEAD"], &["/internal/health"], "Answers only its own network"),
    (&["POST"], &["/api/monitoring/native/{surface}/api/0/envelope/"], "Native crash reports are sanitized and forwarded, never attributed to the current session"),
    (&["POST"], &["/api/csp-report"], "Violation reports need no sign-in; bounded and reduced to an allow list"),
    (&["GET", "HEAD"], &["/.well-known/apple-app-site-association", "/.well-known/assetlinks.json"], "Public app association files"),
    (&["GET", "HEAD"], &["/api/dev/emails"], "Mounted only with the local mail emulator in development"),
    (&["GET", "POST"], &["/api/v1/email/unsubscribe"], "One-click unsubscribe asks for nothing but its signed link"),
    (
        &["GET", "HEAD", "POST"],
        &["/api/auth/callback/{id}"],
        "Provider callbacks authenticate through the OAuth flow",
    ),
    (
        &["GET", "HEAD"],
        &["/api/v1/openapi.json"],
        "Public API specification",
    ),
    (
        &["GET", "HEAD"],
        &[
            "/api/v1/models",
            "/api/v1/tasks/{id}",
            "/api/v1/tasks/{id}/events",
        ],
        "Public API handlers validate their own API keys",
    ),
    (
        &["POST"],
        &[
            "/api/v1/chat/completions",
            "/api/v1/tasks",
            "/api/v1/tasks/{id}/messages",
        ],
        "Public API handlers validate their own API keys",
    ),
    (
        &["GET", "HEAD"],
        &["/api/monitoring/config"],
        "Pre-sign-in browser monitoring setup",
    ),
    (
        &["GET", "HEAD"],
        &["/api/audit-events/export"],
        "Export checks its own session and answers in plain text",
    ),
    (
        &["POST"],
        &[crate::monitoring::MONITORING_TUNNEL_PATH],
        "Telemetry tunnel validates the destination against its configured collector",
    ),
    (
        &["POST"],
        &["/api/devices/pair"],
        "Pairing authenticates through the session it records and the origin rules",
    ),
    (
        &["GET", "HEAD"],
        &["/api/devices", "/api/devices/connect"],
        "Device list checks its own session; connect is the socket upgrade refusal",
    ),
    (
        &["POST"],
        &["/api/devices/self/session"],
        "Tying authenticates the device bearer and the session cookie itself",
    ),
    (
        &["DELETE"],
        &["/api/devices/self", "/api/devices/{deviceId}"],
        "Revokes authenticate the device bearer or the owner session themselves",
    ),
    (
        &["POST"],
        &[
            "/internal/user-devices/request",
            "/internal/user-devices/disconnect",
        ],
        "Internal forwarding authenticates the derived forward secret, never a session",
    ),
    (
        &["GET", "POST", "DELETE"],
        &["/api/devices/browser-egress/bots/{botId}"],
        "Browser consent authenticates the device bearer and the session cookie itself",
    ),
    (
        &["GET"],
        &[
            "/api/devices/browser-egress",
            "/api/devices/browser-egress/join",
            "/internal/user-devices/browser-egress",
        ],
        "The egress tunnels authenticate their tickets, never a session",
    ),
];

/// The mounted auth subsystem owns credential and session checks within this namespace.
pub const AUTH_SESSION_EXEMPT_PREFIX: &str = "/api/auth/";

/// Session exemptions for mounted routes, keyed by Axum's route pattern.
pub fn session_exemption(method: &axum::http::Method, path: &str) -> Option<&'static str> {
    if *method == axum::http::Method::POST && path == "/rpc/health" {
        return Some("Public RPC liveness procedure");
    }
    NON_RPC_SESSION_EXEMPTIONS
        .iter()
        .find_map(|&(methods, paths, reason)| {
            (methods.contains(&method.as_str()) && paths.contains(&path)).then_some(reason)
        })
        .or_else(|| {
            path.starts_with(AUTH_SESSION_EXEMPT_PREFIX)
                .then_some("The auth subsystem handles its own credentials and session checks")
        })
}

#[derive(Clone)]
pub(crate) struct ProductSessionGuard {
    signed_in: SignedInGuard,
    trusted_origins: TrustedOrigins,
}

impl ProductSessionGuard {
    pub(crate) fn new(signed_in: SignedInGuard, trusted_origins: TrustedOrigins) -> Self {
        Self {
            signed_in,
            trusted_origins,
        }
    }

    pub(crate) fn resolver(&self) -> ActorResolver {
        self.signed_in.resolver.clone()
    }

    pub(crate) fn trusted_origins(&self) -> TrustedOrigins {
        self.trusted_origins.clone()
    }
}

/// Apply the signed-in guard to the assembled router before any handler extracts its body.
pub(crate) async fn require_product_session(
    State(guard): State<ProductSessionGuard>,
    request: Request,
    next: Next,
) -> Response {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    // ACC-14 C1: a WebSocket upgrade anywhere but the device
    // connect path is refused here, empty, exactly as the TS
    // upgrade listener refuses it before routing.
    let is_upgrade = request
        .headers()
        .get(axum::http::header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let tunneled = matches!(
        path,
        Some("/api/devices/connect" | "/api/devices/browser-egress" | "/api/devices/browser-egress/join" | "/internal/user-devices/browser-egress")
    );
    if is_upgrade && !tunneled {
        let mut response = axum::body::Body::empty().into_response();
        *response.status_mut() = StatusCode::NOT_FOUND;
        response.headers_mut().insert(
            axum::http::header::CONNECTION,
            "close".parse().expect("static header"),
        );
        return response;
    }
    let exempt = path.is_some_and(|path| session_exemption(request.method(), path).is_some());
    let is_rpc = path.is_some_and(|path| path.starts_with("/rpc/"));
    let bearer = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token);
    if (!exempt || is_rpc)
        && bearer.is_none()
        && guard
            .trusted_origins
            .refuses_cookie_request(request.headers())
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Request origin is not allowed." })),
        )
            .into_response();
    }
    if exempt {
        return next.run(request).await;
    }
    match signed_in_guard(State(guard.signed_in), request, next).await {
        Ok(response) => response,
        Err(error) => error.respond(Json(json!({ "json": error.body() }))),
    }
}

/// Builds a still-authorized probe for long-lived streams (TS rpc-route.ts
/// `stillAuthorized`, lines 79-99): re-resolve the same shape and report
/// whether the same user in the same space comes back. A lookup failure
/// ends the stream instead of being read as a clean authorization; the
/// in-flight coalescing map in TS is left to the integrator's resolver.
pub fn still_authorized_probe(
    resolver: ActorResolver,
    shape: RequestAuthShape,
    expected: Actor,
) -> impl Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + Clone {
    move || {
        let resolver = resolver.clone();
        let shape = shape.clone();
        let expected = expected.clone();
        Box::pin(async move {
            match resolver.0(shape).await {
                Ok(Some(current)) => {
                    current.actor.user_id == expected.user_id
                        && current.actor.space_id == expected.space_id
                }
                Ok(None) | Err(_) => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        extract::Extension,
        http::{Request as HttpRequest, StatusCode},
        routing::get,
    };
    use rakazo_contracts::ids::Id;
    use tower::ServiceExt;

    fn actor(space: &str) -> Actor {
        Actor {
            user_id: Id::new("user_1").unwrap(),
            space_id: Id::new(space).unwrap(),
            email: "a@example.com".to_owned(),
            is_deployment_owner: false,
        }
    }

    fn context(space: &str, paused: Option<bool>) -> ActorContext {
        ActorContext {
            actor: actor(space),
            session_id: Some("session_1".to_owned()),
            space_paused: paused,
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        }
    }

    fn shape(space: Option<&str>, cookie: Option<&str>, auth: Option<&str>) -> RequestAuthShape {
        RequestAuthShape {
            space_id_header: space.map(str::to_owned),
            cookie_header: cookie.map(str::to_owned),
            authorization_header: auth.map(str::to_owned),
            origin_header: None,
        }
    }

    #[test]
    fn shape_parses_bearer_cookie_and_space_header() {
        let bearer = shape(
            Some("space_1"),
            Some("other=1; better-auth.session_token=tok123; Path=/"),
            Some("Bearer native-tok"),
        );
        // Bearer wins over the cookie when both arrive.
        assert_eq!(
            bearer.presented_credential().map(|c| c.token().to_owned()),
            Some("native-tok".to_owned())
        );
        assert!(!bearer.cookie_authenticated());

        let cookie = shape(
            None,
            Some("x=1; __Secure-better-auth.session_token=signed.value=="),
            None,
        );
        assert_eq!(cookie.cookie_session_token(), Some("signed.value=="));
        assert!(cookie.cookie_authenticated());
        assert_eq!(cookie.bearer_token(), None);

        let empty = shape(
            Some("space_1"),
            Some("better-auth.session_token="),
            Some("Bearer "),
        );
        assert_eq!(empty.presented_credential(), None);
        assert_eq!(empty.bearer_token(), None);
    }

    #[test]
    fn procedure_path_maps_rpc_segments() {
        assert_eq!(
            procedure_path_from_uri(&"/rpc/spaces/list".parse().unwrap()),
            "spaces.list"
        );
        assert_eq!(
            procedure_path_from_uri(&"/rpc/threads/subscribe".parse().unwrap()),
            "threads.subscribe"
        );
        assert_eq!(
            procedure_path_from_uri(&"/rpc/spaces/list/extra".parse().unwrap()),
            "spaces.list.extra"
        );
    }

    #[test]
    fn signed_in_decision_matches_ts() {
        // No actor -> UNAUTHORIZED, even for spaces.list.
        assert_eq!(
            check_signed_in(None, "spaces.list", None),
            Err(AuthGuardError::Unauthorized)
        );
        assert_eq!(
            check_signed_in(None, "threads.subscribe", None),
            Err(AuthGuardError::Unauthorized)
        );
        // Paused (known) -> SPACE_PAUSED everywhere except spaces.list.
        let paused = context("space_1", Some(true));
        assert_eq!(
            check_signed_in(Some(&paused), "threads.subscribe", None),
            Err(AuthGuardError::SpacePaused)
        );
        assert_eq!(check_signed_in(Some(&paused), "spaces.list", None), Ok(()));
        // Paused unknown -> re-read through the lookup.
        let unknown = context("space_1", None);
        let lookup: SpacePausedLookup = Arc::new(|space| space == "space_1");
        assert_eq!(
            check_signed_in(Some(&unknown), "threads.get", Some(&lookup)),
            Err(AuthGuardError::SpacePaused)
        );
        assert_eq!(
            check_signed_in(Some(&unknown), "spaces.list", Some(&lookup)),
            Ok(())
        );
        // Known-unpaused never consults the lookup; missing lookup = not paused.
        let open = context("space_1", Some(false));
        assert_eq!(
            check_signed_in(Some(&open), "threads.get", Some(&lookup)),
            Ok(())
        );
        assert_eq!(check_signed_in(Some(&unknown), "threads.get", None), Ok(()));
    }

    fn guarded_app(guard: SignedInGuard) -> Router {
        async fn who(Extension(context): Extension<ActorContext>) -> String {
            format!(
                "{}:{}:{}",
                context.actor.user_id,
                context.actor.space_id,
                context.session_id.as_deref().unwrap_or("")
            )
        }
        Router::new()
            .route("/rpc/spaces/list", get(who))
            .route("/rpc/threads/subscribe", get(who))
            .layer(axum::middleware::from_fn_with_state(guard, signed_in_guard))
    }

    fn request(uri: &str, space: Option<&str>, cookie: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().uri(uri);
        if let Some(space) = space {
            builder = builder.header(SPACE_ID_HEADER, space);
        }
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn middleware_answers_401_without_actor_and_403_when_paused() {
        let mut actors = HashMap::new();
        actors.insert("tok-good".to_owned(), context("space_1", Some(false)));
        actors.insert("tok-paused".to_owned(), context("space_1", Some(true)));
        let app = guarded_app(SignedInGuard::new(ActorResolver::static_map(actors)));

        // No credential at all -> 401 typed UNAUTHORIZED.
        let response = app
            .clone()
            .oneshot(request("/rpc/threads/subscribe", Some("space_1"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "UNAUTHORIZED");
        assert_eq!(body["status"], 401);

        // Wrong space header -> membership miss -> no actor -> 401.
        let response = app
            .clone()
            .oneshot(request(
                "/rpc/threads/subscribe",
                Some("space_other"),
                Some("better-auth.session_token=tok-good"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Paused space -> 403 SPACE_PAUSED on threads, open on spaces.list.
        let cookie = Some("better-auth.session_token=tok-paused");
        let response = app
            .clone()
            .oneshot(request("/rpc/threads/subscribe", Some("space_1"), cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "SPACE_PAUSED");
        assert_eq!(body["message"], "This space is paused");

        let response = app
            .oneshot(request("/rpc/spaces/list", Some("space_1"), cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn middleware_passes_actor_context_to_handlers() {
        let mut actors = HashMap::new();
        actors.insert("tok-good".to_owned(), context("space_1", Some(false)));
        let app = guarded_app(SignedInGuard::new(ActorResolver::static_map(actors)));
        let response = app
            .oneshot(request(
                "/rpc/threads/subscribe",
                Some("space_1"),
                Some("better-auth.session_token=tok-good"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"user_1:space_1:session_1");
    }

    #[test]
    fn presented_raw_token_applies_signed_cookie_rules() {
        let secret = "test-secret-0123456789abcdef";
        let signed = rakazo_auth::sign_session_token("rawtok", secret);

        // Signed bearer verifies; raw bearer refuses under a secret.
        let bearer_signed = shape(None, None, Some(&format!("Bearer {signed}")));
        assert_eq!(
            bearer_signed.presented_raw_token(Some(secret)),
            Some("rawtok".to_owned())
        );
        let bearer_raw = shape(None, None, Some("Bearer rawtok"));
        assert_eq!(bearer_raw.presented_raw_token(Some(secret)), None);
        assert_eq!(
            bearer_raw.presented_raw_token(None),
            Some("rawtok".to_owned()),
            "no secret configured: legacy raw mode"
        );

        // Signed cookie verifies; legacy raw cookie passes; tampered
        // signature is rejected outright (no raw-prefix fallback).
        let cookie_signed = shape(
            None,
            Some(&format!("better-auth.session_token={signed}")),
            None,
        );
        assert_eq!(
            cookie_signed.presented_raw_token(Some(secret)),
            Some("rawtok".to_owned())
        );
        let cookie_raw = shape(None, Some("better-auth.session_token=rawtok"), None);
        assert_eq!(
            cookie_raw.presented_raw_token(Some(secret)),
            Some("rawtok".to_owned())
        );
        let cookie_tampered = shape(
            None,
            Some(&format!("better-auth.session_token={signed}X")),
            None,
        );
        assert_eq!(cookie_tampered.presented_raw_token(Some(secret)), None);
    }

    #[tokio::test]
    async fn static_map_signed_accepts_signed_and_legacy_cookie() {
        let secret = "test-secret-0123456789abcdef";
        let signed = rakazo_auth::sign_session_token("tok-good", secret);
        let mut actors = HashMap::new();
        actors.insert("tok-good".to_owned(), context("space_1", Some(false)));
        let app = guarded_app(SignedInGuard::new(ActorResolver::static_map_signed(
            actors,
            secret.to_owned(),
        )));

        // Signed cookie -> actor.
        let response = app
            .clone()
            .oneshot(request(
                "/rpc/threads/subscribe",
                Some("space_1"),
                Some(&format!("better-auth.session_token={signed}")),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Legacy raw cookie -> actor (cutover tolerance).
        let response = app
            .clone()
            .oneshot(request(
                "/rpc/threads/subscribe",
                Some("space_1"),
                Some("better-auth.session_token=tok-good"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Tampered signed cookie -> 401, never the raw prefix.
        let response = app
            .oneshot(request(
                "/rpc/threads/subscribe",
                Some("space_1"),
                Some(&format!("better-auth.session_token={signed}tamper")),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn resolver_failure_is_internal_not_unauthorized() {
        let resolver = ActorResolver::from_fn(|_shape| async { Err(AuthGuardError::Internal) });
        let app = guarded_app(SignedInGuard::new(resolver));
        let response = app
            .oneshot(request("/rpc/threads/subscribe", None, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
