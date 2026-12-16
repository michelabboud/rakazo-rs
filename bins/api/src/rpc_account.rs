//! Wave 9 batch 1 — account procedures: `aiConsent.*`, `analytics.*`,
//! `apiKeys.*`, `audit/events`, `bootstrap`, `export.*`, `health`, `me`,
//! `onboarding.*`, `preferences.*` (the client-called rows in
//! `docs/wave7-contract-gaps.md` for the `account-rpc.ts` surface, plus the
//! contract siblings `aiConsent.revoke`, `apiKeys.settingsPage`,
//! `export.accountPage`, `onboarding.checklist`).
//! TS sources: apps/api/src/routes/account.ts (aiConsent/analytics/health/
//! me/preferences/audit/export handlers), routes/content.ts (export.*),
//! routes/spaces.ts (`bootstrap`), routes/onboarding.ts +
//! account/{onboarding,onboarding-checklist,first-bot}.ts,
//! bot-access/api-key-routes.ts (`apiKeys.*`), account/ai-consent.ts,
//! auth/identity-confirmation.ts, bots/bot-export.ts (`export.bot`),
//! packages/db/src/account/audit-events.ts (`auditLogAccess`/`listAuditEvents`),
//! packages/adapters/src/models/ai-consent.ts (`aiRecipient`), against
//! packages/contracts/src/account/*.ts.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC `{"json": ...}`
//! envelope; errors reuse `rpc::RpcError`. All procedures are `signedIn`
//! in TS except `health` (`os.health`, sessionless): mount with
//! [`router_with_guard`] so `auth_guard` resolves the actor (health stays
//! outside the guard layer), or the plain [`router`] whose handlers fall
//! back to the fixture actor `user_fixture`/`space_fixture` (the
//! pre-resolver legacy mount, as in `rpc_memory2`).
//!
//! Store: module-scoped in-memory [`AccountStore`] seeded like the sibling
//! stores (TODO(wave-8+): swap for the Postgres twins behind the same pub
//! seams). Offline simplifications (documented seams): the AI-consent
//! recipient list is the seeded credential set, not the model/voice/memory
//! resolution cascade; `bootstrap` carries no groups/sections/routines and
//! a counts-only space entry; `export.bot` ships no memory/routine/workspace
//! files; identity confirmation is a per-user store flag (seeded confirmed
//! for the fixture user) standing in for the session re-auth check; the
//! onboarding app catalog is empty, so `choose` posts its no-cards text and
//! `appConnected` changes no blocks; checklist credits stay disabled
//! (no billing deployment offline).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    account::{
        AI_DISCLOSURE_VERSION, AccountChatPreferences, AccountTokenOutput, AdoptTimezoneInput,
        AiConsentAllowInput, AiConsentDeclineInput, AiConsentQuery, AiConsentRevokeInput,
        AiConsentStatus, AiDataUse, AiRecipient, AnalyticsModelSignInStepInput,
        AnalyticsScreenInput, AppBootstrap, AppConnectedInput, AuditEvent, AuditEventListInput,
        AuditEventPage, AvatarStyle, BootstrapInput, ChatPreferences, ExportManifest,
        ExportManifestBot, FirstBotOutput, HealthOutput, Me, OkOutput, OnboardingChecklist,
        OnboardingChecklistStep, OnboardingChecklistStepId, OnboardingStartOutput,
        PreferencesUpdateInput, SIGNUP_SURVEY_REASON_MAX, SIGNUP_SURVEY_SOURCE_MAX, SignupSurvey,
        UrlOutput, is_valid_time_zone, signup_survey_asks_team_size,
    },
    bots::{Bot, FIRST_BOT_SPAWN_KEY},
    bots_avatar::{BOT_COLOR_LIST, BotAvatarSet, resolve_bot_avatar_set},
    ids::{Actor, ComputerMode, ConversationMode, Id, ReplyMode},
    spaces::Space,
    threads::{ThreadMessage, ThreadSnapshot},
    threads_message_blocks::{ChoiceOption, MessageBlock, MessageRole},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
const FIXTURE_ORG: &str = "org_fixture";
/// TS `deps.env.webOrigin` seam (see rpc_orgs `WEB_ORIGIN`).
pub const WEB_ORIGIN: &str = "http://localhost:3000";
/// TS `API_KEYS_PAGE_PATH` (contracts bot-access.ts).
const API_KEYS_PAGE_PATH: &str = "/account/api-keys";
/// TS `MAX_API_KEYS_PER_ACCOUNT` (bot-access/api-key-routes.ts).
pub const MAX_API_KEYS_PER_ACCOUNT: usize = 50;
/// TS `API_KEY_NAME_LIMIT` (contracts bot-access.ts).
const API_KEY_NAME_LIMIT: usize = 64;
/// TS `AI_PRIVACY_URL` (contracts account/ai-consent.ts).
const AI_PRIVACY_URL: &str = "https://rakazo.com/privacy/";
/// TS `LAB_FEATURES` (contracts labs.ts), fixed rail order.
const LAB_FEATURES: [&str; 5] = ["mail", "calendar", "board", "collections", "brief_updates"];
/// TS `ONBOARDING_CHECKLIST_REWARD_CENTS`: every step pays 200.
const CHECKLIST_REWARD_CENTS: i64 = 200;
/// TS onboarding checklist eligibility window: 30 days.
const ONBOARDING_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn iso_of_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see the module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

/// SHA-256 hex (TS `createHash("sha256")` for consent scopes/recipient keys).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(w[i])
                .wrapping_add(K[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

pub(crate) fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: 409,
    }
}

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".into(),
        status: 403,
    }
}

/// TS `IsolationError`: another Space's record answers as not found.
fn isolation_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".into(),
        status: 404,
    }
}

fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

/// TS zod `.strict()` inputs (analytics): unknown keys are a BAD_REQUEST.
fn strict_keys(input: &Value, allowed: &[&str], procedure: &str) -> Result<(), RpcError> {
    if let Value::Object(map) = input {
        for key in map.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(RpcError::bad_request(format!(
                    "{procedure} input is invalid: unknown field {key}"
                )));
            }
        }
    }
    Ok(())
}

fn out<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| RpcError::bad_request("output is invalid"))
}

/// One account row (the `meDto`/`preferences` seam; Postgres `user` row later).
#[derive(Clone, Debug)]
pub struct UserRecord {
    pub name: String,
    pub email: String,
    pub timezone: Option<String>,
    pub locale: Option<rakazo_contracts::account::AppLocale>,
    pub bot_avatar_set: Option<String>,
    pub composer_model_picker: Option<bool>,
    pub stream_replies: Option<bool>,
    pub notification_sounds: Option<bool>,
    pub labs: Vec<String>,
    pub signup_survey: Option<SignupSurvey>,
    pub signup_surface: Option<String>,
    pub billing_trial_used_at: Option<String>,
    pub billing_enabled: bool,
    pub needs_model: bool,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub is_admin: bool,
    pub created_at: String,
    pub identity_confirmed: bool,
    pub has_chat_history: bool,
    pub has_routine: bool,
}

impl UserRecord {
    fn fresh(actor: &Actor) -> Self {
        Self {
            name: actor.email.clone(),
            email: actor.email.clone(),
            timezone: None,
            locale: None,
            bot_avatar_set: None,
            composer_model_picker: None,
            stream_replies: None,
            notification_sounds: None,
            labs: Vec::new(),
            signup_survey: None,
            signup_surface: None,
            billing_trial_used_at: None,
            billing_enabled: false,
            needs_model: false,
            default_provider: Some("openai".into()),
            default_model: Some("gpt-5".into()),
            is_admin: false,
            created_at: now_iso(),
            identity_confirmed: false,
            has_chat_history: false,
            has_routine: false,
        }
    }
}

/// One bot row the account procedures read (roster/onboarding/export seams).
#[derive(Clone, Debug)]
pub struct BotRecord {
    pub id: String,
    pub space_id: String,
    pub owner_id: String,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub color: String,
    pub avatar_set: Option<String>,
    pub avatar_set_pinned: bool,
    pub spawn_key: Option<String>,
    pub thread_id: String,
    pub archived: bool,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct ThreadMessageRecord {
    pub id: String,
    pub thread_id: String,
    pub seq: i64,
    pub role: MessageRole,
    pub blocks: Vec<MessageBlock>,
    pub bot_id: Option<String>,
    pub author_user_id: Option<String>,
    pub created_at: String,
}



/// TS `ApiKeySchema` (contracts bot-access.ts; no Rust contracts twin yet).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyDto {
    pub id: Id,
    pub name: String,
    pub start: Option<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

/// TS `CreatedApiKeySchema` = ApiKey + the one-time `key`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedApiKeyDto {
    #[serde(flatten)]
    pub key_row: ApiKeyDto,
    pub key: String,
}

#[derive(Clone, Debug)]
struct SpaceSeed {
    name: String,
    is_default: bool,
    created_by: String,
}

#[derive(Debug)]
struct Inner {
    users: HashMap<String, UserRecord>,
    bots: Vec<BotRecord>,
    messages: Vec<ThreadMessageRecord>,
    thread_space: HashMap<String, String>,
    consents: HashMap<(String, String), HashSet<String>>,
    declines: HashMap<(String, String), HashSet<String>>,
    api_keys: Vec<rakazo_auth::api_keys::StoredApiKey>,
    audit_events: Vec<AuditEvent>,
    memberships: HashMap<(String, String), String>,
    space_org: HashMap<String, String>,
    spaces: HashMap<String, SpaceSeed>,
    pending_logins: HashMap<String, String>,
    connected_apps: HashSet<(String, String)>,
    export_tokens: HashSet<String>,
    captured: Vec<Value>,
    next_counter: u64,
}

/// Generic analytics forwarding endpoint env var. Consent/config
/// model: analytics events are forwarded only when the operator sets
/// this endpoint; there is no fixed destination in code and nothing
/// is sent anywhere by default.
pub const ANALYTICS_ENDPOINT_ENV: &str = "RAKAZO_ANALYTICS_ENDPOINT";
/// Optional bearer token for the analytics endpoint above.
pub const ANALYTICS_TOKEN_ENV: &str = "RAKAZO_ANALYTICS_TOKEN";

fn analytics_sink() -> Option<(String, Option<String>)> {
    static SINK: std::sync::OnceLock<Option<(String, Option<String>)>> = std::sync::OnceLock::new();
    SINK.get_or_init(|| {
        let endpoint = std::env::var(ANALYTICS_ENDPOINT_ENV).ok()?;
        let endpoint = endpoint.trim().to_string();
        if endpoint.is_empty()
            || !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
        {
            return None;
        }
        let token = std::env::var(ANALYTICS_TOKEN_ENV)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Some((endpoint, token))
    })
    .clone()
}

/// Best-effort forward of one captured analytics event to the
/// operator-configured generic HTTP sink. No-op when unconfigured.
fn forward_analytics_event(event: Value) {
    let Some((endpoint, token)) = analytics_sink() else {
        return;
    };
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async {
            let mut request = reqwest::Client::new()
                .post(&endpoint)
                .header("content-type", "application/json")
                .timeout(std::time::Duration::from_secs(3))
                .json(&event);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let _ = request.send().await;
        });
    });
}

/// In-memory account store (see the module doc for the Postgres swap seam).
pub struct AccountStore {
    inner: Mutex<Inner>,
    /// The live auth store owns the session and serializes key writes with mailbox proof.
    key_auth: Option<crate::auth_routes::AuthStore>,
    /// Optional billing store whose spending-window timezone follows
    /// this store's preference writes (review M4): the served router
    /// attaches it so a preference change is live for spending reads
    /// without a second source of truth.
    billing_timezones: Option<Arc<crate::rpc_billing2::Billing2Store>>,
}

impl Default for AccountStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

#[allow(clippy::too_many_arguments)]
fn seeded_bot(
    id: &str,
    space_id: &str,
    owner: &str,
    name: &str,
    color: &str,
    avatar_set: Option<&str>,
    spawn_key: Option<&str>,
    thread_id: &str,
    archived: bool,
) -> BotRecord {
    BotRecord {
        id: id.into(),
        space_id: space_id.into(),
        owner_id: owner.into(),
        name: name.into(),
        description: String::new(),
        instructions: String::new(),
        color: color.into(),
        avatar_set: avatar_set.map(str::to_owned),
        avatar_set_pinned: false,
        spawn_key: spawn_key.map(str::to_owned),
        thread_id: thread_id.into(),
        archived,
        created_at: SEED_TIME.into(),
    }
}

fn seeded_audit(
    id: &str,
    created_at: &str,
    actor_type: rakazo_contracts::account::AuditActorType,
    actor_id: Option<&str>,
    actor_label: Option<&str>,
    action: &str,
) -> AuditEvent {
    AuditEvent {
        id: id.into(),
        created_at: created_at.into(),
        organization_id: FIXTURE_ORG.into(),
        space_id: Some(FIXTURE_SPACE.into()),
        space_name: Some("Fixture Space".into()),
        actor_type,
        actor_id: actor_id.map(str::to_owned),
        actor_label: actor_label.map(str::to_owned),
        action: action.into(),
        target_type: None,
        target_id: None,
        target_label: None,
        outcome: rakazo_contracts::account::AuditOutcome::Success,
        run_id: None,
        thread_id: None,
        ip: None,
        user_agent: None,
        metadata: Default::default(),
    }
}

impl AccountStore {
    /// Seeded store: the fixture user/space/org, chief+helper roster, one
    /// archived bot, and three audit events (newest last in the vec).
    pub fn new_seeded() -> Self {
        use rakazo_contracts::account::AuditActorType;
        let mut users = HashMap::new();
        let fixture = UserRecord {
            name: "Fixture User".into(),
            identity_confirmed: true,
            created_at: SEED_TIME.into(),
            ..UserRecord::fresh(&fixture_actor())
        };
        users.insert(FIXTURE_USER.to_owned(), fixture);
        let orange = BOT_COLOR_LIST
            .iter()
            .find(|c| c.id == "orange")
            .map(|c| c.hex)
            .unwrap_or("#FF781C");
        let bots = vec![
            seeded_bot(
                "bot_fixture_chief",
                FIXTURE_SPACE,
                FIXTURE_USER,
                "Chief",
                orange,
                Some("organic"),
                Some(FIRST_BOT_SPAWN_KEY),
                "thread_fixture_chief",
                false,
            ),
            seeded_bot(
                "bot_fixture_helper",
                FIXTURE_SPACE,
                FIXTURE_USER,
                "Helper",
                "#2563eb",
                None,
                None,
                "thread_fixture_helper",
                false,
            ),
            seeded_bot(
                "bot_fixture_archived",
                FIXTURE_SPACE,
                FIXTURE_USER,
                "Archived",
                "#94a3b8",
                None,
                None,
                "thread_fixture_archived",
                true,
            ),
        ];
        let mut thread_space = HashMap::new();
        for bot in &bots {
            thread_space.insert(bot.thread_id.clone(), bot.space_id.clone());
        }
        let messages = vec![ThreadMessageRecord {
            id: "msg_fixture_helper_1".into(),
            thread_id: "thread_fixture_helper".into(),
            seq: 1,
            role: MessageRole::User,
            blocks: vec![MessageBlock::Text {
                text: "Hello helper".into(),
                peer_inline: None,
            }],
            bot_id: Some("bot_fixture_helper".into()),
            author_user_id: Some(FIXTURE_USER.into()),
            created_at: SEED_TIME.into(),
        }];
        let mut memberships = HashMap::new();
        memberships.insert(
            (FIXTURE_ORG.to_owned(), FIXTURE_USER.to_owned()),
            "owner".into(),
        );
        let mut space_org = HashMap::new();
        space_org.insert(FIXTURE_SPACE.to_owned(), FIXTURE_ORG.to_owned());
        let mut spaces = HashMap::new();
        spaces.insert(
            FIXTURE_SPACE.to_owned(),
            SpaceSeed {
                name: "Fixture Space".into(),
                is_default: true,
                created_by: FIXTURE_USER.into(),
            },
        );
        let mut pending_logins = HashMap::new();
        pending_logins.insert("login_fixture".to_owned(), FIXTURE_USER.to_owned());
        let audit_events = vec![
            seeded_audit(
                "audit_fixture_1",
                "2026-12-11T00:00:00.000Z",
                AuditActorType::System,
                None,
                None,
                "account.created",
            ),
            seeded_audit(
                "audit_fixture_2",
                "2026-12-11T01:00:00.000Z",
                AuditActorType::Bot,
                Some("bot_fixture_chief"),
                Some("Chief"),
                "tool.call",
            ),
            seeded_audit(
                "audit_fixture_3",
                "2026-12-11T02:00:00.000Z",
                AuditActorType::User,
                Some(FIXTURE_USER),
                Some("fixture@example.com"),
                "bot.created",
            ),
        ];
        Self {
            inner: Mutex::new(Inner {
                users,
                bots,
                messages,
                thread_space,
                consents: HashMap::new(),
                declines: HashMap::new(),
                api_keys: Vec::new(),
                audit_events,
                memberships,
                space_org,
                spaces,
                pending_logins,
                connected_apps: HashSet::new(),
                export_tokens: HashSet::new(),
                captured: Vec::new(),
                next_counter: 1,
            }),
            billing_timezones: None,
            key_auth: None,
        }
    }

    /// Attach the billing store so preference timezone writes feed its
    /// spending windows (review M4). Builder: call before wrapping in
    /// `Arc` for the served router.
    pub fn with_billing_timezones(
        mut self,
        billing: Arc<crate::rpc_billing2::Billing2Store>,
    ) -> Self {
        self.billing_timezones = Some(billing);
        self
    }

    pub(crate) fn with_api_key_auth(mut self, auth: crate::auth_routes::AuthStore) -> Self {
        self.key_auth = Some(auth);
        self
    }

    /// Push the authoritative preference timezone into billing (called
    /// with no account lock held).
    fn sync_billing_timezone(&self, user_id: &str, timezone: Option<&str>) {
        if let Some(billing) = &self.billing_timezones {
            billing.set_user_timezone(user_id, timezone);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("account store mutex poisoned")
    }

    /// The actor's user row, created on first sight (offline twin of the
    /// better-auth `user` row the guard's session read resolves).
    pub fn ensure_user(&self, actor: &Actor) -> UserRecord {
        let mut inner = self.lock();
        ensure_user_locked(&mut inner, actor)
    }

    /// Identity-confirmation seam: marks the user's session confirmed for
    /// `apiKeys.create`/`export.accountToken` (TS session re-auth check).
    pub fn set_identity_confirmed(&self, actor: &Actor, confirmed: bool) {
        let mut inner = self.lock();
        ensure_user_locked(&mut inner, actor);
        if let Some(record) = inner.users.get_mut(actor.user_id.as_str()) {
            record.identity_confirmed = confirmed;
        }
    }

    /// Org-membership seam for `audit/events` role scoping in tests.
    pub fn seed_membership(&self, organization_id: &str, user_id: &str, role: &str) {
        self.lock().memberships.insert(
            (organization_id.to_owned(), user_id.to_owned()),
            role.to_owned(),
        );
    }

    /// Analytics capture seam: events the handlers recorded, in order.
    pub fn captured_events(&self) -> Vec<Value> {
        self.lock().captured.clone()
    }

    /// Thread messages for a thread (onboarding/export assertions).
    pub fn thread_messages(&self, thread_id: &str) -> Vec<ThreadMessageRecord> {
        self.lock()
            .messages
            .iter()
            .filter(|m| m.thread_id == thread_id)
            .cloned()
            .collect()
    }
}

fn ensure_user_locked(inner: &mut Inner, actor: &Actor) -> UserRecord {
    inner
        .users
        .entry(actor.user_id.as_str().to_owned())
        .or_insert_with(|| UserRecord::fresh(actor))
        .clone()
}

/// TS `resolveLabs` with no deployment labs: known stored features only.
fn resolve_labs(stored: &[String]) -> Vec<String> {
    LAB_FEATURES
        .iter()
        .filter(|f| stored.iter().any(|s| s == *f))
        .map(|f| (*f).to_owned())
        .collect()
}

/// TS `toggleStoredLab`: filter the feature out, re-append when enabled.
fn toggle_stored_lab(stored: &[String], feature: &str, enabled: bool) -> Vec<String> {
    let mut next: Vec<String> = stored
        .iter()
        .filter(|s| s.as_str() != feature)
        .cloned()
        .collect();
    if enabled {
        next.push(feature.to_owned());
    }
    next
}

/// TS `meDto` (routes/shared.ts) over the seeded record. Deployment-wide
/// knobs (nav links, wallet provider, meetings, experiments) are the
/// offline defaults documented in the module header.
fn me_dto(user: &UserRecord, actor: &Actor) -> Me {
    let labs = resolve_labs(&user.labs);
    Me {
        meetings_enabled: None,
        inbound_origin: None,
        max_upload_size_bytes: None,
        max_attachments_per_message: None,
        labs: labs.clone(),
        labs_available: LAB_FEATURES.iter().map(|f| (*f).to_owned()).collect(),
        ticket_board_enabled: labs.iter().any(|l| l == "board"),
        phone_calls_enabled: false,
        nav_links: Vec::new(),
        user_id: actor.user_id.clone(),
        email: user.email.clone(),
        name: user.name.clone(),
        space_id: actor.space_id.clone(),
        is_deployment_owner: false,
        is_admin: user.is_admin,
        needs_model: user.needs_model,
        default_provider: user.default_provider.clone(),
        default_model: user.default_model.clone(),
        default_credential_id: Some(None),
        host_credential_provider: None,
        host_credential_source: None,
        computer_host: None,
        can_choose_host_computer: false,
        sandbox_provider: "docker".into(),
        computer_settings_enabled: Some(false),
        template_sharing_enabled: Some(false),
        mcp_stdio_enabled: false,
        avatar_style: AvatarStyle::Organic,
        bot_avatar_set: Some(
            match resolve_bot_avatar_set(user.bot_avatar_set.as_deref()) {
                BotAvatarSet::Rakazo => "rakazo",
                BotAvatarSet::Organic => "organic",
            }
            .to_owned(),
        ),
        chat_preferences: Some(AccountChatPreferences {
            chat: ChatPreferences {
                composer_model_picker: user.composer_model_picker,
                stream_replies: user.stream_replies,
            },
            notification_sounds: user.notification_sounds,
        }),
        timezone: Some(user.timezone.clone()),
        locale: Some(user.locale.map(|locale| {
            serde_json::to_value(locale)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        })),
        billing_enabled: user.billing_enabled,
        needs_signup_survey: Some(user.billing_enabled && user.signup_survey.is_none()),
        signup_survey_before_payment: Some(false),
        onboarding_walkthrough: Some(false),
        payment_wallet_provider: Some(None),
    }
}

fn bot_dto(bot: &BotRecord) -> Bot {
    Bot {
        meetings_enabled: None,
        id: bot.id.clone(),
        space_id: bot.space_id.clone(),
        owner_id: Some(bot.owner_id.clone()),
        name: bot.name.clone(),
        title: String::new(),
        description: bot.description.clone(),
        instructions: bot.instructions.clone(),
        instruction_history: None,
        color: bot.color.clone(),
        avatar_set: bot.avatar_set.as_deref().map(|s| match s {
            "rakazo" => BotAvatarSet::Rakazo,
            _ => BotAvatarSet::Organic,
        }),
        avatar_set_pinned: Some(bot.avatar_set_pinned),
        default_avatar_set: None,
        notify_on_finish: true,
        pinned: false,
        section_id: None,
        archived_at: bot.archived.then(|| SEED_TIME.to_owned()),
        unread: false,
        snoozed_until: None,
        parent_bot_id: None,
        memory_scope: None,
        thread_id: bot.thread_id.clone(),
        preview: String::new(),
        status: "idle".into(),
        thread_status: None,
        run_error_id: None,
        computer_mode: ComputerMode::Team,
        updated_at: SEED_TIME.into(),
        created_at: bot.created_at.clone(),
        voice_id: None,
        auto_speak: false,
        model_provider: None,
        model_id: None,
        model_credential_id: None,
        thinking_level: None,
        team_chat_ambient_enabled: false,
        team_chat_rules: String::new(),
        cross_space_communication: None,
        daily_check_ins: None,
        fleet_management: true,
        reply_mode: ReplyMode::default(),
        conversation_mode: ConversationMode::default(),
        can_change_conversation_mode: None,
        disabled_builtin_tools: Vec::new(),
        webhook_configured: false,
        spawn_key: bot.spawn_key.clone(),
        incoming_call: None,
    }
}

fn message_dto(record: &ThreadMessageRecord) -> ThreadMessage {
    ThreadMessage {
        id: record.id.clone(),
        thread_id: record.thread_id.clone(),
        seq: record.seq,
        role: record.role,
        blocks: record.blocks.clone(),
        bot_id: record.bot_id.clone(),
        author: record.author_user_id.as_ref().map(|user| {
            rakazo_contracts::threads::MessageAuthor {
                id: user.clone(),
                name: user.clone(),
            }
        }),
        reply_to_message_id: None,
        reply_quote: None,
        reply_quotes: None,
        reply_preview: None,
        run_id: None,
        call_id: None,
        created_at: record.created_at.clone(),
    }
}

// ---------------------------------------------------------------------------
// AI consent (TS account/ai-consent.ts + adapters models/ai-consent.ts)
// ---------------------------------------------------------------------------

fn ai_use_str(use_: AiDataUse) -> &'static str {
    match use_ {
        AiDataUse::Model => "model",
        AiDataUse::Voice => "voice",
        AiDataUse::Memory => "memory",
    }
}

fn ai_privacy_url(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "cursor" => "https://cursor.com/privacy",
        "openrouter" => "https://openrouter.ai/privacy",
        "openai" => "https://openai.com/policies/privacy-policy/",
        "openai-codex" => "https://openai.com/policies/privacy-policy/",
        "anthropic" => "https://www.anthropic.com/legal/privacy",
        "google" => "https://policies.google.com/privacy",
        "vercel-ai-gateway" => "https://vercel.com/legal/privacy-policy",
        "elevenlabs" => "https://elevenlabs.io/privacy-policy",
        "cartesia" => "https://cartesia.ai/legal/privacy",
        "fish-audio" => "https://fish.audio/privacy/",
        "xai" => "https://x.ai/legal/privacy-policy",
        "supermemory" => "https://supermemory.ai/privacy",
        "honcho" => "https://app.honcho.dev/privacy",
        "hindsight" => "https://vectorize.io/privacy",
        "mnemoverse" => "https://mnemoverse.com/docs/legal/privacy-policy",
        _ => return None,
    })
}

fn ai_recipient_name(provider: &str, use_: AiDataUse) -> String {
    match use_ {
        AiDataUse::Voice => match provider {
            "elevenlabs" => "ElevenLabs",
            "cartesia" => "Cartesia",
            "openai" => "OpenAI",
            other => other,
        }
        .to_owned(),
        AiDataUse::Memory => match provider {
            "supermemory" => "Supermemory",
            "honcho" => "Honcho",
            "hindsight" => "Hindsight",
            "mnemoverse" => "Mnemoverse",
            other => other,
        }
        .to_owned(),
        AiDataUse::Model => match provider {
            "cursor" => "Cursor",
            "t3code" => "T3 Code",
            "openai-compatible" => "Custom AI server",
            "openai" => "OpenAI",
            "anthropic" => "Anthropic",
            other => other,
        }
        .to_owned(),
    }
}

fn url_origin(endpoint: &str) -> Option<String> {
    let (scheme, rest) = endpoint.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    let host = rest.split('/').next().unwrap_or("");
    // Strip userinfo: never expose it in a disclosure (TS aiRecipient).
    let host = host.rsplit('@').next().unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

/// TS `aiRecipient` (adapters): one approval per service, keyed by
/// sha256(JSON [use, provider, endpoint]).
fn ai_recipient(provider: &str, use_: AiDataUse, endpoint: &str) -> Option<AiRecipient> {
    if provider == "scripted" {
        return None;
    }
    let key_material = serde_json::to_string(&vec![
        ai_use_str(use_).to_owned(),
        provider.to_owned(),
        endpoint.to_owned(),
    ])
    .expect("string vec serializes");
    let name = ai_recipient_name(provider, use_);
    let name = match url_origin(endpoint) {
        Some(origin) => format!("{name} ({origin})"),
        None => name,
    };
    Some(AiRecipient {
        key: sha256_hex(key_material.as_bytes()),
        name,
        data_use: use_,
        detail: if matches!(provider, "openrouter" | "vercel-ai-gateway") {
            "Forwards to model providers".into()
        } else {
            String::new()
        },
        privacy_url: ai_privacy_url(provider).map(str::to_owned),
        allowed: false,
        optional: None,
        declined: None,
    })
}

struct RecipientSeed {
    provider: &'static str,
    use_: AiDataUse,
    endpoint: &'static str,
    optional: bool,
}

/// The seeded credential set the offline status discloses (module-doc seam).
fn recipient_seeds() -> Vec<RecipientSeed> {
    vec![
        RecipientSeed {
            provider: "openai",
            use_: AiDataUse::Model,
            endpoint: "",
            optional: false,
        },
        RecipientSeed {
            provider: "anthropic",
            use_: AiDataUse::Model,
            endpoint: "",
            optional: true,
        },
        RecipientSeed {
            provider: "supermemory",
            use_: AiDataUse::Memory,
            endpoint: "",
            optional: false,
        },
        RecipientSeed {
            provider: "elevenlabs",
            use_: AiDataUse::Voice,
            endpoint: "",
            optional: false,
        },
    ]
}

/// TS `consentScope`: sha256(JSON [userId, spaceId, pageId?]).
fn consent_scope(user_id: &str, space_id: &str, page_id: Option<&str>) -> String {
    let mut parts = vec![user_id.to_owned(), space_id.to_owned()];
    if let Some(page) = page_id {
        parts.push(page.to_owned());
    }
    let material = serde_json::to_string(&parts).expect("string vec serializes");
    sha256_hex(material.as_bytes())
}

/// TS `FOCUS_OPTIONS` (account/onboarding.ts): id/letter/label/summary/apps.
struct FocusOption {
    id: &'static str,
    letter: &'static str,
    label: &'static str,
    summary: &'static str,
}

const FOCUS_OPTIONS: [FocusOption; 4] = [
    FocusOption {
        id: "day",
        letter: "A",
        label: "Day-to-day work",
        summary: "Slack, calendar, and email",
    },
    FocusOption {
        id: "inbox",
        letter: "B",
        label: "Inbox & email",
        summary: "email and calendar",
    },
    FocusOption {
        id: "research",
        letter: "C",
        label: "Research & writing",
        summary: "the web, notes, and docs",
    },
    FocusOption {
        id: "everything",
        letter: "D",
        label: "A bit of everything",
        summary: "Slack, calendar, and email",
    },
];

fn consent_key(actor: &Actor) -> (String, String) {
    (
        actor.user_id.as_str().to_owned(),
        actor.space_id.as_str().to_owned(),
    )
}

impl AccountStore {
    fn consent_status_locked(
        inner: &Inner,
        actor: &Actor,
        query: &AiConsentQuery,
    ) -> AiConsentStatus {
        let key = consent_key(actor);
        let allowed: HashSet<String> = inner.consents.get(&key).cloned().unwrap_or_default();
        if let Some(page_id) = query.page_id.as_deref() {
            // Seeded page-revision recipient seam: only the fixture page names one.
            let recipients = if page_id == "page_fixture" {
                ai_recipient("openai", AiDataUse::Model, "")
                    .map(|mut r| {
                        r.allowed = allowed.contains(&r.key);
                        r
                    })
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            return AiConsentStatus {
                scope: consent_scope(
                    actor.user_id.as_str(),
                    actor.space_id.as_str(),
                    Some(page_id),
                ),
                version: AI_DISCLOSURE_VERSION.into(),
                recipients,
                privacy_url: Some(AI_PRIVACY_URL.into()),
            };
        }
        let uses = query
            .uses
            .clone()
            .unwrap_or_else(|| vec![AiDataUse::Model, AiDataUse::Memory, AiDataUse::Voice]);
        let declined: HashSet<String> = inner.declines.get(&key).cloned().unwrap_or_default();
        let recipients = recipient_seeds()
            .into_iter()
            .filter(|seed| uses.contains(&seed.use_))
            .filter_map(|seed| {
                ai_recipient(seed.provider, seed.use_, seed.endpoint)
                    .map(|recipient| (recipient, seed.optional))
            })
            .map(|(mut recipient, optional)| {
                recipient.allowed = allowed.contains(&recipient.key);
                if optional {
                    recipient.optional = Some(true);
                    recipient.declined = Some(declined.contains(&recipient.key));
                }
                recipient
            })
            .collect();
        AiConsentStatus {
            scope: consent_scope(actor.user_id.as_str(), actor.space_id.as_str(), None),
            version: AI_DISCLOSURE_VERSION.into(),
            recipients,
            privacy_url: Some(AI_PRIVACY_URL.into()),
        }
    }

    fn ai_consent_allow(
        &self,
        actor: &Actor,
        input: &AiConsentAllowInput,
    ) -> Result<AiConsentStatus, RpcError> {
        if input.keys.is_empty() || input.keys.len() > 200 {
            return Err(RpcError::bad_request(
                "aiConsent.allow keys must hold between 1 and 200 entries",
            ));
        }
        let query = AiConsentQuery {
            page_id: input.page_id.clone(),
            settings_scope: input.settings_scope,
            ..AiConsentQuery::default()
        };
        let mut inner = self.lock();
        let current = Self::consent_status_locked(&inner, actor, &query);
        let known: HashSet<&str> = current.recipients.iter().map(|r| r.key.as_str()).collect();
        if input.scope != current.scope
            || input.version != current.version
            || input.keys.iter().any(|k| !known.contains(k.as_str()))
        {
            return Err(conflict("AI data sharing changed. Review it again."));
        }
        let key = consent_key(actor);
        if let Some(declines) = inner.declines.get_mut(&key) {
            declines.retain(|k| !input.keys.contains(k));
        }
        let granted = inner.consents.entry(key).or_default();
        for recipient_key in &input.keys {
            granted.insert(recipient_key.clone());
        }
        Ok(AiConsentStatus {
            recipients: current
                .recipients
                .into_iter()
                .map(|mut r| {
                    if input.keys.contains(&r.key) {
                        r.allowed = true;
                    }
                    r
                })
                .collect(),
            ..current
        })
    }

    fn ai_consent_decline(
        &self,
        actor: &Actor,
        input: &AiConsentDeclineInput,
    ) -> Result<OkOutput, RpcError> {
        if input.keys.is_empty() || input.keys.len() > 200 {
            return Err(RpcError::bad_request(
                "aiConsent.decline keys must hold between 1 and 200 entries",
            ));
        }
        let query = AiConsentQuery {
            bot_id: input.bot_id.clone(),
            group_id: input.group_id.clone(),
            routine_id: input.routine_id.clone(),
            ..AiConsentQuery::default()
        };
        let mut inner = self.lock();
        let current = Self::consent_status_locked(&inner, actor, &query);
        let optional: HashSet<&str> = current
            .recipients
            .iter()
            .filter(|r| r.optional == Some(true))
            .map(|r| r.key.as_str())
            .collect();
        if input.scope != current.scope
            || input.version != current.version
            || input.keys.iter().any(|k| !optional.contains(k.as_str()))
        {
            return Err(conflict("AI data sharing changed. Review it again."));
        }
        let declined = inner.declines.entry(consent_key(actor)).or_default();
        for recipient_key in &input.keys {
            declined.insert(recipient_key.clone());
        }
        Ok(OkOutput { ok: true })
    }

    fn ai_consent_revoke(
        &self,
        actor: &Actor,
        input: &AiConsentRevokeInput,
    ) -> Result<AiConsentStatus, RpcError> {
        let mut inner = self.lock();
        let key = consent_key(actor);
        match &input.key {
            Some(recipient_key) => {
                if let Some(set) = inner.consents.get_mut(&key) {
                    set.remove(recipient_key);
                }
                if let Some(set) = inner.declines.get_mut(&key) {
                    set.remove(recipient_key);
                }
            }
            None => {
                inner.consents.remove(&key);
                inner.declines.remove(&key);
            }
        }
        Ok(Self::consent_status_locked(
            &inner,
            actor,
            &AiConsentQuery::default(),
        ))
    }

    fn require_identity(inner: &Inner, actor: &Actor) -> Result<(), RpcError> {
        let confirmed = inner
            .users
            .get(actor.user_id.as_str())
            .map(|u| u.identity_confirmed)
            .unwrap_or(false);
        if confirmed {
            Ok(())
        } else {
            Err(RpcError {
                code: "IDENTITY_CONFIRMATION_REQUIRED",
                message: "Confirm it's you".into(),
                status: 403,
            })
        }
    }

    pub(crate) fn api_key_dto(record: &rakazo_auth::api_keys::StoredApiKey) -> ApiKeyDto {
        ApiKeyDto {
            id: id_of(&record.id),
            name: record.name.clone().unwrap_or_default(),
            start: record.start.clone(),
            created_at: iso_of_ms(record.created_at_ms),
            last_used_at: record.last_request_ms.map(iso_of_ms),
        }
    }

    pub(crate) fn api_key_name(input: &Value) -> Result<String, RpcError> {
        let parsed: rakazo_contracts::account::ApiKeyCreateInput = parse(input, "apiKeys.create")?;
        let name = parsed.name.trim();
        if name.is_empty() || name.chars().count() > API_KEY_NAME_LIMIT {
            return Err(RpcError::bad_request(
                "apiKeys.create name must hold between 1 and 64 characters",
            ));
        }
        Ok(name.to_owned())
    }

    fn with_memory_api_keys<T>(
        &self,
        inner: &mut Inner,
        actor: &Actor,
        session_id: Option<&str>,
        use_keys: impl FnOnce(&mut Vec<rakazo_auth::api_keys::StoredApiKey>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        match &self.key_auth {
            Some(auth) => auth
                .with_session_api_keys(
                    actor.user_id.as_str(),
                    session_id.ok_or_else(RpcError::unauthorized)?,
                    use_keys,
                )
                .map_err(api_key_session_error)?,
            None => use_keys(&mut inner.api_keys),
        }
    }

    fn api_keys_create(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        input: &Value,
    ) -> Result<CreatedApiKeyDto, RpcError> {
        let name = Self::api_key_name(input)?;
        let mut inner = self.lock();
        ensure_user_locked(&mut inner, actor);
        Self::require_identity(&inner, actor)?;
        self.with_memory_api_keys(&mut inner, actor, session_id, |keys| {
            let user_id = actor.user_id.as_str();
            let mine = keys.iter().filter(|key| key.reference_id == user_id).count();
            if mine >= MAX_API_KEYS_PER_ACCOUNT {
                return Err(conflict("Delete a key before adding another"));
            }
            let created = Self::mint_api_key(user_id, &name).map_err(RpcError::bad_request)?;
            let key_row = Self::api_key_dto(&created.record);
            keys.push(created.record);
            Ok(CreatedApiKeyDto { key_row, key: created.plaintext })
        })
    }

    /// Mint one BA-form api key for `user_id` (shared by the memory and
    /// Postgres issuance paths; entropy from the OS like TS plugin).
    pub(crate) fn mint_api_key(
        user_id: &str,
        name: &str,
    ) -> Result<rakazo_auth::api_keys::CreatedApiKey, String> {
        use std::io::Read;
        let mut entropy = [0u8; rakazo_auth::api_keys::API_KEY_ENTROPY_BYTES];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut entropy))
            .map_err(|_| "OS entropy unavailable".to_string())?;
        let id = crate::store_pg::unique_id("key");
        rakazo_auth::api_keys::create_api_key(
            &id,
            user_id,
            name,
            &entropy,
            chrono::Utc::now().timestamp_millis(),
            None,
        )
        .map_err(|e| e.to_string())
    }

    /// Postgres-backed `apiKeys.*` (H9a): the same rows the public API
    /// verifies against. The identity gate mirrors the memory path when
    /// the user is known to this store; PG-provisioned users are gated
    /// by the signed-in guard that fronts this router in live wiring.
    async fn dispatch_api_keys_pg(
        &self,
        auth: &crate::auth_store_pg::PgAuthStore,
        actor: &Actor,
        session_id: Option<&str>,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let repo = rakazo_db::ApiKeyRepository::new(auth.pool().clone());
        let user_id = actor.user_id.as_str();
        let storage = |_: rakazo_db::DbError| api_key_storage_error();
        let database = |error: sqlx::Error| storage(error.into());
        match procedure {
            "create" => {
                let session_id = session_id.ok_or_else(RpcError::unauthorized)?;
                let name = Self::api_key_name(input)?;
                {
                    let inner = self.lock();
                    if inner.users.contains_key(user_id) {
                        Self::require_identity(&inner, actor)?;
                    }
                }
                // Read the key count from a fresh snapshot after any account lock wait.
                let mut tx = repo.pool().begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                    .await
                    .map_err(database)?;
                auth.lock_session_owner(&mut tx, user_id, session_id, crate::auth_routes::now_unix)
                    .await
                    .map_err(api_key_session_error)?;
                let mine: i64 = sqlx::query_scalar(
                    r#"SELECT count(*) FROM api_keys WHERE "referenceId" = $1"#,
                )
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(database)?;
                if mine >= MAX_API_KEYS_PER_ACCOUNT as i64 {
                    return Err(conflict("Delete a key before adding another"));
                }
                let created = Self::mint_api_key(user_id, &name)
                    .map_err(RpcError::bad_request)?;
                let record = rakazo_db::ApiKeyRepository::create_on(&mut *tx, &created.record)
                    .await
                    .map_err(storage)?;
                let output = out(CreatedApiKeyDto {
                    key_row: Self::api_key_dto(&record),
                    key: created.plaintext,
                })?;
                tx.commit().await.map_err(database)?;
                Ok(output)
            }
            "list" => {
                let rows = repo
                    .list_for_reference(user_id)
                    .await
                    .map_err(storage)?;
                Ok(serde_json::to_value(
                    rows.iter().map(Self::api_key_dto).collect::<Vec<_>>(),
                )
                .unwrap_or(Value::Null))
            }
            "revoke" => {
                let parsed: IdInput = parse(input, "apiKeys.revoke")?;
                let removed = repo
                    .delete(parsed.id.as_str(), user_id)
                    .await
                    .map_err(storage)?;
                if !removed {
                    return Err(RpcError {
                        code: "NOT_FOUND",
                        message: "Not Found".into(),
                        status: 404,
                    });
                }
                Ok(json!({ "ok": true }))
            }
            other => Err(RpcError::not_found(&format!("apiKeys.{other}"))),
        }
    }

    fn audit_events(
        &self,
        actor: &Actor,
        input: &AuditEventListInput,
    ) -> Result<AuditEventPage, RpcError> {
        if !(1..=500).contains(&input.limit) {
            return Err(RpcError::bad_request(
                "audit.events limit must hold between 1 and 500",
            ));
        }
        let filters = [
            input.filter.space_id.as_deref(),
            input.filter.actor_id.as_deref(),
            input.filter.action.as_deref(),
            input.cursor.as_deref(),
        ];
        if filters.iter().flatten().any(|v| v.chars().count() > 128) {
            return Err(RpcError::bad_request(
                "audit.events filter text exceeds 128 characters",
            ));
        }
        // TS matchesNoEvent: a NUL byte matches nothing, answered without a read.
        if filters.iter().flatten().any(|v| v.contains('\0')) {
            return Ok(AuditEventPage {
                events: Vec::new(),
                next_cursor: None,
            });
        }
        let inner = self.lock();
        let org = inner
            .space_org
            .get(actor.space_id.as_str())
            .cloned()
            .ok_or_else(forbidden)?;
        let role = inner
            .memberships
            .get(&(org.clone(), actor.user_id.as_str().to_owned()))
            .cloned()
            .ok_or_else(forbidden)?;
        if role == "guest" {
            return Err(forbidden());
        }
        // Owners/admins read everyone's; a plain member only their own.
        let forced_actor = (role == "member").then(|| actor.user_id.as_str().to_owned());
        let mut rows: Vec<&AuditEvent> = inner
            .audit_events
            .iter()
            .filter(|e| e.organization_id == org)
            .filter(|e| {
                forced_actor
                    .as_ref()
                    .map(|me| e.actor_id.as_deref() == Some(me.as_str()))
                    .unwrap_or(true)
            })
            .filter(|e| {
                input
                    .filter
                    .space_id
                    .as_ref()
                    .map(|v| e.space_id.as_deref() == Some(v.as_str()))
                    .unwrap_or(true)
            })
            .filter(|e| {
                input
                    .filter
                    .actor_id
                    .as_ref()
                    .map(|v| e.actor_id.as_deref() == Some(v.as_str()))
                    .unwrap_or(true)
            })
            .filter(|e| {
                input
                    .filter
                    .action
                    .as_ref()
                    .map(|v| &e.action == v)
                    .unwrap_or(true)
            })
            .filter(|e| {
                input
                    .filter
                    .from
                    .as_ref()
                    .map(|v| e.created_at.as_str() >= v.as_str())
                    .unwrap_or(true)
            })
            .filter(|e| {
                input
                    .filter
                    .to
                    .as_ref()
                    .map(|v| e.created_at.as_str() < v.as_str())
                    .unwrap_or(true)
            })
            .collect();
        rows.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let start = match &input.cursor {
            Some(cursor) => match rows.iter().position(|e| &e.id == cursor) {
                Some(pos) => pos + 1,
                None => {
                    return Ok(AuditEventPage {
                        events: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => 0,
        };
        let limit = input.limit as usize;
        let page: Vec<AuditEvent> = rows
            .into_iter()
            .skip(start)
            .take(limit + 1)
            .cloned()
            .collect();
        let has_more = page.len() > limit;
        let mut page = page;
        page.truncate(limit);
        let next_cursor = if has_more {
            page.last().map(|e| e.id.clone())
        } else {
            None
        };
        Ok(AuditEventPage {
            events: page,
            next_cursor,
        })
    }

    fn bot_in_space(inner: &Inner, actor: &Actor, bot_id: &str) -> Result<BotRecord, RpcError> {
        inner
            .bots
            .iter()
            .find(|b| b.id == bot_id && b.space_id == actor.space_id.as_str())
            .cloned()
            .ok_or_else(isolation_not_found)
    }

    fn append_message(
        &self,
        inner: &mut Inner,
        bot: &BotRecord,
        role: MessageRole,
        blocks: Vec<MessageBlock>,
        author_user_id: Option<String>,
    ) -> String {
        let seq = inner
            .messages
            .iter()
            .filter(|m| m.thread_id == bot.thread_id)
            .map(|m| m.seq)
            .max()
            .unwrap_or(0)
            + 1;
        let id = format!("msg_{}", inner.next_counter);
        inner.next_counter += 1;
        inner.messages.push(ThreadMessageRecord {
            id: id.clone(),
            thread_id: bot.thread_id.clone(),
            seq,
            role,
            blocks,
            bot_id: Some(bot.id.clone()),
            author_user_id,
            created_at: now_iso(),
        });
        id
    }

    /// TS `promptFocus`: post the focus card while the thread is still idle
    /// (no user message, no choice/ask block already asking).
    fn prompt_focus(&self, bot: &BotRecord) {
        let mut inner = self.lock();
        let thread = &bot.thread_id;
        let already_asks = inner
            .messages
            .iter()
            .filter(|m| &m.thread_id == thread)
            .any(|m| {
                m.role == MessageRole::User
                    || m.blocks.iter().any(|b| {
                        matches!(b, MessageBlock::Choice { .. } | MessageBlock::Ask { .. })
                    })
            });
        if already_asks {
            return;
        }
        let bot = bot.clone();
        self.append_message(
            &mut inner,
            &bot,
            MessageRole::Bot,
            vec![MessageBlock::Choice {
                question: "What do you want me on first?".into(),
                subtitle: None,
                options: FOCUS_OPTIONS
                    .iter()
                    .map(|o| ChoiceOption {
                        id: o.id.into(),
                        letter: o.letter.into(),
                        label: o.label.into(),
                    })
                    .collect(),
                answer_id: None,
            }],
            None,
        );
    }

    /// TS `answerPendingChoice`: answer the first pending choice block.
    fn answer_pending_choice_static(inner: &mut Inner, bot: &BotRecord, answer_id: &str) -> bool {
        let thread = bot.thread_id.clone();
        let pending = inner
            .messages
            .iter_mut()
            .filter(|m| m.thread_id == thread)
            .find(|m| {
                m.blocks.iter().any(|b| {
                    matches!(
                        b,
                        MessageBlock::Choice {
                            answer_id: None,
                            ..
                        }
                    )
                })
            });
        let Some(message) = pending else {
            return false;
        };
        for block in &mut message.blocks {
            if let MessageBlock::Choice {
                answer_id: slot, ..
            } = block
                && slot.is_none()
            {
                *slot = Some(answer_id.to_owned());
            }
        }
        true
    }

    fn onboarding_choose(
        &self,
        actor: &Actor,
        bot_id: &str,
        option_id: &str,
    ) -> Result<OkOutput, RpcError> {
        // TS chooseFocus resolves the option before the bot thread.
        let option = FOCUS_OPTIONS
            .iter()
            .find(|o| o.id == option_id)
            .ok_or_else(isolation_not_found)?;
        let summary = option.summary;
        let mut inner = self.lock();
        let bot = Self::bot_in_space(&inner, actor, bot_id)?;
        if !Self::answer_pending_choice_static(&mut inner, &bot, option.id) {
            return Ok(OkOutput { ok: true });
        }
        let capitalized = {
            let mut chars = summary.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        };
        self.append_message(
            &mut inner,
            &bot,
            MessageRole::Bot,
            vec![MessageBlock::Text {
                text: format!(
                    "Got it. {capitalized}. I’ll see what’s already connected so I don’t make you set something up twice."
                ),
                peer_inline: None,
            }],
            None,
        );
        // Offline catalog seam: no managed apps, so the no-cards text posts.
        self.append_message(
            &mut inner,
            &bot,
            MessageRole::Bot,
            vec![MessageBlock::Text {
                text: "What would you like to work on first?".into(),
                peer_inline: None,
            }],
            None,
        );
        Ok(OkOutput { ok: true })
    }

    fn has_chat_history(inner: &Inner, actor: &Actor) -> bool {
        let user = inner.users.get(actor.user_id.as_str());
        let flagged = user.map(|u| u.has_chat_history).unwrap_or(false);
        flagged
            || inner
                .bots
                .iter()
                .any(|b| b.owner_id == actor.user_id.as_str())
    }

    fn ensure_first_bot(&self, actor: &Actor) -> Result<FirstBotOutput, RpcError> {
        let mut inner = self.lock();
        ensure_user_locked(&mut inner, actor);
        // Existing Chief: spawn key wins, then the name (first-bot.ts).
        let chief = inner
            .bots
            .iter()
            .filter(|b| b.space_id == actor.space_id.as_str() && !b.archived)
            .find(|b| b.spawn_key.as_deref() == Some(FIRST_BOT_SPAWN_KEY))
            .or_else(|| {
                inner
                    .bots
                    .iter()
                    .filter(|b| b.space_id == actor.space_id.as_str() && !b.archived)
                    .find(|b| b.name == "Chief")
            })
            .map(|b| b.id.clone());
        if let Some(bot_id) = chief {
            return Ok(FirstBotOutput {
                bot_id: Some(id_of(&bot_id)),
            });
        }
        if Self::has_chat_history(&inner, actor) {
            // Re-check Chief once more (concurrent-create seam), then null.
            return Ok(FirstBotOutput { bot_id: None });
        }
        let orange = BOT_COLOR_LIST
            .iter()
            .find(|c| c.id == "orange")
            .map(|c| c.hex)
            .unwrap_or("#FF781C")
            .to_owned();
        let n = inner.next_counter;
        inner.next_counter += 1;
        let bot = BotRecord {
            id: format!("bot_first_{n}"),
            space_id: actor.space_id.as_str().to_owned(),
            owner_id: actor.user_id.as_str().to_owned(),
            name: "Chief".into(),
            description: String::new(),
            instructions: String::new(),
            color: orange,
            avatar_set: None,
            avatar_set_pinned: false,
            spawn_key: Some(FIRST_BOT_SPAWN_KEY.into()),
            thread_id: format!("thread_first_{n}"),
            archived: false,
            created_at: now_iso(),
        };
        inner.bots.push(bot.clone());
        inner
            .thread_space
            .insert(bot.thread_id.clone(), bot.space_id.clone());
        let bot_id = bot.id.clone();
        drop(inner);
        // Best-effort intro seams: intro run enqueue is a no-op offline;
        // the focus card posts while the thread is still idle.
        self.prompt_focus(&bot);
        Ok(FirstBotOutput {
            bot_id: Some(id_of(&bot_id)),
        })
    }

    fn checklist(&self, actor: &Actor) -> Result<OnboardingChecklist, RpcError> {
        let mut inner = self.lock();
        let user = ensure_user_locked(&mut inner, actor);
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let space = inner.spaces.get(&space_id);
        let within_window = chrono::DateTime::parse_from_rfc3339(&user.created_at)
            .map(|created| {
                (chrono::Utc::now() - created.with_timezone(&chrono::Utc)).num_seconds()
                    <= ONBOARDING_WINDOW_SECS
            })
            .unwrap_or(false);
        let eligible = space
            .map(|s| s.is_default && s.created_by == user_id)
            .unwrap_or(false)
            && within_window;
        if !eligible {
            return Ok(OnboardingChecklist {
                eligible: false,
                credits_enabled: false,
                total_reward_cents: 0,
                earned_reward_cents: 0,
                steps: Vec::new(),
            });
        }
        let first_message = inner.messages.iter().any(|m| {
            m.role == MessageRole::User
                && m.author_user_id.as_deref() == Some(user_id.as_str())
                && inner.thread_space.get(&m.thread_id).map(|s| s.as_str())
                    == Some(space_id.as_str())
        });
        let connect_app = inner
            .connected_apps
            .contains(&(space_id.clone(), user_id.clone()));
        let bot_count = inner
            .bots
            .iter()
            .filter(|b| b.space_id == space_id && b.owner_id == user_id)
            .count();
        let completed = [
            (OnboardingChecklistStepId::FirstMessage, first_message),
            (OnboardingChecklistStepId::ConnectApp, connect_app),
            (OnboardingChecklistStepId::CreateRoutine, user.has_routine),
            (OnboardingChecklistStepId::SecondBot, bot_count >= 2),
        ];
        // Credits stay disabled offline (no billing deployment), so every
        // step pays 0 and nothing is granted (module-doc seam).
        let credits_enabled = false;
        let steps: Vec<OnboardingChecklistStep> = completed
            .into_iter()
            .map(|(id, done)| OnboardingChecklistStep {
                id,
                completed: done,
                reward_cents: if credits_enabled {
                    CHECKLIST_REWARD_CENTS
                } else {
                    0
                },
            })
            .collect();
        Ok(OnboardingChecklist {
            eligible: true,
            credits_enabled,
            total_reward_cents: 0,
            earned_reward_cents: 0,
            steps,
        })
    }

    fn preferences_update(
        &self,
        actor: &Actor,
        input: &PreferencesUpdateInput,
    ) -> Result<Me, RpcError> {
        let patch = &input.chat_preferences;
        let patch_empty = patch.as_ref().is_none_or(|p| {
            p.chat.composer_model_picker.is_none()
                && p.chat.stream_replies.is_none()
                && p.notification_sounds.is_none()
        });
        if input.avatar_style.is_none()
            && input.bot_avatar_set.is_none()
            && patch_empty
            && input.timezone.is_none()
            && input.locale.is_none()
            && input.lab_toggle.is_none()
        {
            return Err(RpcError::bad_request("Nothing to update"));
        }
        if patch.is_some() && patch_empty {
            return Err(RpcError::bad_request("Nothing to update"));
        }
        if let Some(Some(tz)) = &input.timezone
            && !is_valid_time_zone(tz)
        {
            return Err(RpcError::bad_request("Unknown timezone"));
        }
        if let Some(toggle) = &input.lab_toggle
            && !LAB_FEATURES.contains(&toggle.feature.as_str())
        {
            return Err(RpcError::bad_request(
                "preferences.update labToggle feature is invalid",
            ));
        }
        let mut inner = self.lock();
        let user_id = actor.user_id.as_str().to_owned();
        let record = inner
            .users
            .entry(user_id.clone())
            .or_insert_with(|| UserRecord::fresh(actor));
        if let Some(locale) = input.locale {
            record.locale = Some(locale);
        }
        if let Some(set) = &input.bot_avatar_set {
            record.bot_avatar_set = Some(set.clone());
        }
        if let Some(patch) = patch {
            if patch.chat.composer_model_picker.is_some() {
                record.composer_model_picker = patch.chat.composer_model_picker;
            }
            if patch.chat.stream_replies.is_some() {
                record.stream_replies = patch.chat.stream_replies;
            }
            if patch.notification_sounds.is_some() {
                record.notification_sounds = patch.notification_sounds;
            }
        }
        if let Some(timezone) = &input.timezone {
            record.timezone = timezone.clone();
        }
        if let Some(toggle) = &input.lab_toggle {
            record.labs = toggle_stored_lab(&record.labs, &toggle.feature, toggle.enabled);
        }
        // Every unpinned bot of this user follows the new default set.
        if let Some(set) = &input.bot_avatar_set {
            for bot in inner
                .bots
                .iter_mut()
                .filter(|b| b.owner_id == user_id && !b.avatar_set_pinned)
            {
                bot.avatar_set = Some(set.clone());
            }
        }
        let user = ensure_user_locked(&mut inner, actor);
        let dto = me_dto(&user, actor);
        let synced_timezone = user.timezone.clone();
        drop(inner);
        self.sync_billing_timezone(&user_id, synced_timezone.as_deref());
        Ok(dto)
    }

    fn bootstrap(&self, actor: &Actor, input: &BootstrapInput) -> Result<AppBootstrap, RpcError> {
        let mut inner = self.lock();
        let user = ensure_user_locked(&mut inner, actor);
        let space_id = actor.space_id.as_str().to_owned();
        let mut bots: Vec<BotRecord> = inner
            .bots
            .iter()
            .filter(|b| b.space_id == space_id && !b.archived)
            .cloned()
            .collect();
        bots.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        let archived_bots: Vec<BotRecord> = inner
            .bots
            .iter()
            .filter(|b| b.space_id == space_id && b.archived)
            .cloned()
            .collect();
        let requested = input
            .bot_id
            .as_ref()
            .and_then(|id| bots.iter().find(|b| b.id == id.as_str()).cloned());
        let active = requested.clone().or_else(|| bots.first().cloned());
        let bot_space_id = match &input.bot_id {
            Some(id) if requested.is_none() => inner
                .bots
                .iter()
                .find(|b| b.id == id.as_str())
                .map(|b| id_of(&b.space_id)),
            _ => None,
        };
        let thread = active.as_ref().map(|bot| {
            let mut messages: Vec<ThreadMessage> = inner
                .messages
                .iter()
                .filter(|m| m.thread_id == bot.thread_id)
                .map(message_dto)
                .collect();
            messages.sort_by_key(|m| m.seq);
            let cursor = messages.iter().map(|m| m.seq).max().unwrap_or(0);
            serde_json::to_value(ThreadSnapshot {
                thread_id: bot.thread_id.clone(),
                space_id: Some(space_id.clone()),
                cursor,
                messages,
                older_cursor: None,
                bot_id: Some(bot.id.clone()),
                group_id: None,
                group_name: None,
                members: None,
                run: None,
                active_runs: Some(Vec::new()),
                computer: None,
            })
            .unwrap_or(Value::Null)
        });
        let space_seed = inner.spaces.get(&space_id);
        let first_bot_due =
            bots.is_empty() && archived_bots.is_empty() && !Self::has_chat_history(&inner, actor);
        let space = Space {
            id: actor.space_id.clone(),
            name: space_seed
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "Fixture Space".into()),
            is_default: space_seed.map(|s| s.is_default).unwrap_or(false),
            has_content: !bots.is_empty() || !archived_bots.is_empty(),
            can_rename: None,
            can_delete: None,
            shared: None,
            has_guests: None,
            bot_count: Some(bots.len() as i64),
            bots: Vec::new(),
            groups: Vec::new(),
            external_conversations: Vec::new(),
            bot_sections: Vec::new(),
        };
        Ok(AppBootstrap {
            me: me_dto(&user, actor),
            bots: bots
                .iter()
                .map(bot_dto)
                .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
                .collect(),
            groups: Vec::new(),
            bot_sections: Vec::new(),
            archived_bots: archived_bots
                .iter()
                .map(bot_dto)
                .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
                .collect(),
            archived_groups: Vec::new(),
            thread,
            routines: Vec::new(),
            spaces: vec![space],
            first_bot_due,
            bot_space_id,
            group_space_id: None,
        })
    }

    fn export_bot(&self, actor: &Actor, bot_id: &str) -> Result<ExportManifest, RpcError> {
        let inner = self.lock();
        let bot = Self::bot_in_space(&inner, actor, bot_id)?;
        let mut history: Vec<ThreadMessage> = inner
            .messages
            .iter()
            .filter(|m| m.thread_id == bot.thread_id)
            .map(message_dto)
            .collect();
        history.sort_by_key(|m| m.seq);
        Ok(ExportManifest {
            version: 1,
            exported_at: now_iso(),
            bot: ExportManifestBot {
                name: bot.name.clone(),
                description: bot.description.clone(),
                instructions: bot.instructions.clone(),
                color: Some(bot.color.clone()),
                avatar_set: Some(
                    match resolve_bot_avatar_set(bot.avatar_set.as_deref()) {
                        BotAvatarSet::Rakazo => "rakazo",
                        BotAvatarSet::Organic => "organic",
                    }
                    .to_owned(),
                ),
            },
            memory: Vec::new(),
            routines: Vec::new(),
            files: Vec::new(),
            history: history
                .into_iter()
                .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
                .collect(),
        })
    }

    /// Dispatch one account procedure over the seeded store. Single-segment
    /// procedures (`health`, `me`, `bootstrap`) arrive with `domain == ""`.
    pub fn dispatch(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        self.dispatch_with_session(actor, None, domain, procedure, input)
    }

    fn dispatch_with_session(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let path = if domain.is_empty() {
            procedure.to_owned()
        } else {
            format!("{domain}/{procedure}")
        };
        match (domain, procedure) {
            ("", "health") => out(HealthOutput {
                ok: true,
                version: "0.1.0".into(),
            }),
            ("", "me") => {
                let user = self.ensure_user(actor);
                out(me_dto(&user, actor))
            }
            ("", "bootstrap") => {
                let parsed: BootstrapInput = if input.is_null() {
                    BootstrapInput {
                        bot_id: None,
                        group_id: None,
                    }
                } else {
                    parse(input, "bootstrap")?
                };
                out(self.bootstrap(actor, &parsed)?)
            }
            ("aiConsent", "status") => {
                let parsed: AiConsentQuery = if input.is_null() {
                    AiConsentQuery::default()
                } else {
                    parse(input, "aiConsent.status")?
                };
                let inner = self.lock();
                out(Self::consent_status_locked(&inner, actor, &parsed))
            }
            ("aiConsent", "allow") => {
                let parsed: AiConsentAllowInput = parse(input, "aiConsent.allow")?;
                out(self.ai_consent_allow(actor, &parsed)?)
            }
            ("aiConsent", "decline") => {
                let parsed: AiConsentDeclineInput = parse(input, "aiConsent.decline")?;
                out(self.ai_consent_decline(actor, &parsed)?)
            }
            ("aiConsent", "revoke") => {
                let parsed: AiConsentRevokeInput = parse(input, "aiConsent.revoke")?;
                out(self.ai_consent_revoke(actor, &parsed)?)
            }
            ("analytics", "screen") => {
                strict_keys(input, &["screen", "surface"], "analytics.screen")?;
                let parsed: AnalyticsScreenInput = parse(input, "analytics.screen")?;
                let event = json!({
                    "name": "screen_viewed",
                    "screen": serde_json::to_value(parsed.screen).unwrap_or(Value::Null),
                    "surface": serde_json::to_value(parsed.surface).unwrap_or(Value::Null),
                });
                forward_analytics_event(event.clone());
                let mut inner = self.lock();
                inner.captured.push(event);
                out(OkOutput { ok: true })
            }
            ("analytics", "modelSignInStep") => {
                strict_keys(input, &["loginId", "step"], "analytics.modelSignInStep")?;
                let parsed: AnalyticsModelSignInStepInput =
                    parse(input, "analytics.modelSignInStep")?;
                if parsed.login_id.is_empty() || parsed.login_id.chars().count() > 64 {
                    return Err(RpcError::bad_request(
                        "analytics.modelSignInStep loginId must hold between 1 and 64 characters",
                    ));
                }
                let mut inner = self.lock();
                // TS bestEffort-looks-up the pending sign-in; capture only
                // when one is pending for this actor, always answer ok.
                if inner
                    .pending_logins
                    .get(&parsed.login_id)
                    .map(|u| u.as_str())
                    == Some(actor.user_id.as_str())
                {
                    let event = json!({
                        "name": "model_sign_in_step",
                        "loginId": parsed.login_id,
                        "step": serde_json::to_value(parsed.step).unwrap_or(Value::Null),
                    });
                    forward_analytics_event(event.clone());
                    inner.captured.push(event);
                }
                out(OkOutput { ok: true })
            }
            ("apiKeys", "list") => {
                self.with_memory_api_keys(&mut self.lock(), actor, session_id, |keys| {
                    let mut mine: Vec<_> = keys
                        .iter()
                        .filter(|k| k.reference_id == actor.user_id.as_str())
                        .collect();
                    mine.sort_by(|a, b| {
                        b.created_at_ms
                            .cmp(&a.created_at_ms)
                            .then(b.id.cmp(&a.id))
                    });
                    out(mine.into_iter().map(Self::api_key_dto).collect::<Vec<_>>())
                })
            }
            ("apiKeys", "create") => out(self.api_keys_create(actor, session_id, input)?),
            ("apiKeys", "revoke") => {
                let parsed: IdInput = parse(input, "apiKeys.revoke")?;
                self.with_memory_api_keys(&mut self.lock(), actor, session_id, |keys| {
                    let before = keys.len();
                    keys.retain(|k| {
                        !(k.id == parsed.id.as_str() && k.reference_id == actor.user_id.as_str())
                    });
                    if keys.len() == before {
                        return Err(RpcError {
                            code: "NOT_FOUND",
                            message: "Not Found".into(),
                            status: 404,
                        });
                    }
                    out(OkOutput { ok: true })
                })
            }
            ("apiKeys", "settingsPage") => out(UrlOutput {
                url: format!("{WEB_ORIGIN}{API_KEYS_PAGE_PATH}"),
            }),
            ("audit", "events") => {
                let parsed: AuditEventListInput = parse(input, "audit.events")?;
                out(self.audit_events(actor, &parsed)?)
            }
            ("preferences", "update") => {
                let parsed: PreferencesUpdateInput = parse(input, "preferences.update")?;
                out(self.preferences_update(actor, &parsed)?)
            }
            ("preferences", "adoptTimezone") => {
                let parsed: AdoptTimezoneInput = parse(input, "preferences.adoptTimezone")?;
                if !is_valid_time_zone(&parsed.timezone) {
                    return Err(RpcError::bad_request("Unknown timezone"));
                }
                let mut inner = self.lock();
                // Conditional in one statement in TS: only while none saved.
                let adopt = {
                    let record = inner
                        .users
                        .entry(actor.user_id.as_str().to_owned())
                        .or_insert_with(|| UserRecord::fresh(actor));
                    if record.timezone.is_none() {
                        record.timezone = Some(parsed.timezone.clone());
                        true
                    } else {
                        false
                    }
                };
                let _ = adopt;
                let user = ensure_user_locked(&mut inner, actor);
                let dto = me_dto(&user, actor);
                let synced_timezone = user.timezone.clone();
                drop(inner);
                self.sync_billing_timezone(actor.user_id.as_str(), synced_timezone.as_deref());
                out(dto)
            }
            ("onboarding", "signupSurvey") => {
                let parsed: SignupSurvey = parse(input, "onboarding.signupSurvey")?;
                let reason = parsed
                    .reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let source = parsed
                    .source
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if reason
                    .as_ref()
                    .is_some_and(|s| s.chars().count() > SIGNUP_SURVEY_REASON_MAX)
                    || source
                        .as_ref()
                        .is_some_and(|s| s.chars().count() > SIGNUP_SURVEY_SOURCE_MAX)
                {
                    return Err(RpcError::bad_request(
                        "onboarding.signupSurvey answers exceed their length limits",
                    ));
                }
                let team_size = if signup_survey_asks_team_size(parsed.use_) {
                    parsed.team_size
                } else {
                    None
                };
                let mut inner = self.lock();
                let record = inner
                    .users
                    .entry(actor.user_id.as_str().to_owned())
                    .or_insert_with(|| UserRecord::fresh(actor));
                record.signup_survey = Some(SignupSurvey {
                    reason,
                    use_: parsed.use_,
                    team_size,
                    source,
                });
                out(OkOutput { ok: true })
            }
            ("onboarding", "checklist") => out(self.checklist(actor)?),
            ("onboarding", "firstBot") => out(self.ensure_first_bot(actor)?),
            ("onboarding", "start") => {
                let parsed: BotIdInput = parse(input, "onboarding.start")?;
                let inner = self.lock();
                Self::bot_in_space(&inner, actor, parsed.bot_id.as_str())?;
                let first = inner
                    .bots
                    .iter()
                    .filter(|b| b.space_id == actor.space_id.as_str() && !b.archived)
                    .min_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
                out(OnboardingStartOutput {
                    ok: true,
                    first_bot: first
                        .map(|b| b.id == parsed.bot_id.as_str())
                        .unwrap_or(false),
                })
            }
            ("onboarding", "promptFocus") => {
                let parsed: BotIdInput = parse(input, "onboarding.promptFocus")?;
                let bot = {
                    let inner = self.lock();
                    Self::bot_in_space(&inner, actor, parsed.bot_id.as_str())?
                };
                self.prompt_focus(&bot);
                out(OkOutput { ok: true })
            }
            ("onboarding", "choose") => {
                let parsed: ChooseInput = parse(input, "onboarding.choose")?;
                out(self.onboarding_choose(actor, parsed.bot_id.as_str(), &parsed.option_id)?)
            }
            ("onboarding", "dismissFocus") => {
                let parsed: BotIdInput = parse(input, "onboarding.dismissFocus")?;
                let mut inner = self.lock();
                let bot = Self::bot_in_space(&inner, actor, parsed.bot_id.as_str())?;
                Self::answer_pending_choice_static(&mut inner, &bot, "_dismissed");
                out(OkOutput { ok: true })
            }
            ("onboarding", "appConnected") => {
                let parsed: AppConnectedInput = parse(input, "onboarding.appConnected")?;
                let inner = self.lock();
                let bot = Self::bot_in_space(&inner, actor, parsed.bot_id.as_str())?;
                if let Some(thread_id) = &parsed.thread_id
                    && thread_id.as_str() != bot.thread_id
                {
                    return Err(isolation_not_found());
                }
                // Offline catalog seam: no connected entry resolves, so no
                // blocks change (TS returns early the same way).
                out(OkOutput { ok: true })
            }
            ("export", "bot") => {
                let parsed: BotIdInput = parse(input, "export.bot")?;
                out(self.export_bot(actor, parsed.bot_id.as_str())?)
            }
            ("export", "accountToken") => {
                let mut inner = self.lock();
                ensure_user_locked(&mut inner, actor);
                Self::require_identity(&inner, actor)?;
                let n = inner.next_counter;
                inner.next_counter += 1;
                let token = format!("export_{}_{n}", actor.user_id.as_str());
                inner.export_tokens.insert(token.clone());
                out(AccountTokenOutput { token })
            }
            ("export", "accountPage") => out(rakazo_contracts::account::ExportAccountPageOutput {
                url: format!("{WEB_ORIGIN}/account-data/export"),
                import_url: Some(format!("{WEB_ORIGIN}/account-data/import")),
            }),
            _ => Err(RpcError::not_found(&path)),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct IdInput {
    id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotIdInput {
    bot_id: Id,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChooseInput {
    bot_id: Id,
    option_id: String,
}

/// Router with a freshly seeded store (unguarded legacy mount; see the
/// module doc for the fixture-actor fallback). `health` needs no actor.
pub fn router() -> Router {
    router_with_store(Arc::new(AccountStore::new_seeded()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<AccountStore>) -> Router {
    build_router(store, None)
}

/// Router with the `signedIn` guard over every procedure except the
/// sessionless `health` (TS `os.health`).
pub fn router_with_guard(store: Arc<AccountStore>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard))
}

fn build_router(store: Arc<AccountStore>, guard: Option<SignedInGuard>) -> Router {
    const SINGLE: [(&str, &str); 3] = [("health", ""), ("me", ""), ("bootstrap", "")];
    const NESTED: [(&str, &str, &str); 25] = [
        ("/rpc/aiConsent/status", "aiConsent", "status"),
        ("/rpc/aiConsent/allow", "aiConsent", "allow"),
        ("/rpc/aiConsent/decline", "aiConsent", "decline"),
        ("/rpc/aiConsent/revoke", "aiConsent", "revoke"),
        ("/rpc/analytics/screen", "analytics", "screen"),
        (
            "/rpc/analytics/modelSignInStep",
            "analytics",
            "modelSignInStep",
        ),
        ("/rpc/apiKeys/list", "apiKeys", "list"),
        ("/rpc/apiKeys/create", "apiKeys", "create"),
        ("/rpc/apiKeys/revoke", "apiKeys", "revoke"),
        ("/rpc/apiKeys/settingsPage", "apiKeys", "settingsPage"),
        ("/rpc/audit/events", "audit", "events"),
        ("/rpc/preferences/update", "preferences", "update"),
        (
            "/rpc/preferences/adoptTimezone",
            "preferences",
            "adoptTimezone",
        ),
        ("/rpc/onboarding/signupSurvey", "onboarding", "signupSurvey"),
        ("/rpc/onboarding/checklist", "onboarding", "checklist"),
        ("/rpc/onboarding/firstBot", "onboarding", "firstBot"),
        ("/rpc/onboarding/start", "onboarding", "start"),
        ("/rpc/onboarding/promptFocus", "onboarding", "promptFocus"),
        ("/rpc/onboarding/choose", "onboarding", "choose"),
        ("/rpc/onboarding/dismissFocus", "onboarding", "dismissFocus"),
        ("/rpc/onboarding/appConnected", "onboarding", "appConnected"),
        ("/rpc/export/bot", "export", "bot"),
        ("/rpc/export/accountToken", "export", "accountToken"),
        ("/rpc/export/accountPage", "export", "accountPage"),
        ("/rpc/bootstrap", "", "bootstrap"),
    ];
    let state = AccountState { store };
    let mut authed = Router::new();
    for (path, _domain) in SINGLE {
        if path == "health" {
            continue;
        }
        let full = format!("/rpc/{path}");
        authed = authed.route(&full, procedure_route(path, ""));
    }
    for (path, domain, procedure) in NESTED {
        if path == "/rpc/bootstrap" {
            continue;
        }
        authed = authed.route(path, procedure_route(procedure, domain));
    }
    let authed = authed.with_state(state.clone());
    let authed = match guard {
        Some(guard) => authed.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => authed,
    };
    let health = Router::new()
        .route("/rpc/health", procedure_route("health", ""))
        .with_state(state);
    health.merge(authed)
}

#[derive(Clone)]
struct AccountState {
    store: Arc<AccountStore>,
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(procedure: &'static str, domain: &'static str) -> MethodRouter<AccountState> {
    post(
        move |State(state): State<AccountState>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let (actor, session_id) = actor
                .map(|Extension(ctx)| (ctx.actor, ctx.session_id))
                .unwrap_or_else(|| (fixture_actor(), None));
            handle_envelope(&state.store, &actor, session_id.as_deref(), domain, procedure, body).await
        },
    )
}

async fn handle_envelope(
    store: &AccountStore,
    actor: &Actor,
    session_id: Option<&str>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    let result = if domain == "apiKeys"
        && matches!(procedure, "create" | "list" | "revoke")
        && let Some(auth) = store.key_auth.as_ref().and_then(|auth| auth.pg_backend())
    {
        store.dispatch_api_keys_pg(&auth, actor, session_id, procedure, &input).await
    } else {
        store.dispatch_with_session(actor, session_id, domain, procedure, &input)
    };
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

pub(crate) fn api_key_storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "API key storage failed".to_string(),
        status: 500,
    }
}

pub(crate) fn api_key_session_error(error: crate::auth_routes::AuthError) -> RpcError {
    if error.status == 401 {
        RpcError::unauthorized()
    } else {
        api_key_storage_error()
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        // TS oRPC errors are `{"json": {code, message, status}}`
        // (apps/api/src/router.test.ts:631); clients read `parsed.json`
        // (apps/mobile/lib/api/api.ts:807). The bare object left
        // code/message undefined on every error (F1 for this module).
        Json(json!({
            "json": {
                "code": err.code,
                "message": err.message,
                "status": err.status,
            },
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> Actor {
        actor(FIXTURE_USER, FIXTURE_SPACE)
    }

    fn call(store: &AccountStore, who: &Actor, domain: &str, proc: &str, input: Value) -> Value {
        store
            .dispatch(who, domain, proc, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &AccountStore,
        who: &Actor,
        domain: &str,
        proc: &str,
        input: Value,
    ) -> RpcError {
        store
            .dispatch(who, domain, proc, &input)
            .expect_err("procedure fails")
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn health_me_bootstrap_shapes() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let health = call(&store, &who, "", "health", Value::Null);
        assert_eq!(health["ok"], true);
        assert_eq!(health["version"], "0.1.0");

        let me = call(&store, &who, "", "me", Value::Null);
        assert_eq!(me["userId"], "user_fixture");
        assert_eq!(me["spaceId"], "space_fixture");
        assert_eq!(me["email"], "fixture@example.com");
        assert_eq!(me["name"], "Fixture User");
        assert_eq!(me["avatarStyle"], "organic");
        assert_eq!(me["botAvatarSet"], "organic");
        assert_eq!(me["isDeploymentOwner"], false);
        assert_eq!(me["timezone"], Value::Null);
        assert_eq!(me["labs"], json!([]));
        assert_eq!(me["ticketBoardEnabled"], false);

        let boot = call(&store, &who, "", "bootstrap", json!({}));
        assert_eq!(boot["me"]["userId"], "user_fixture");
        let bot_ids: Vec<&str> = boot["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["id"].as_str().unwrap())
            .collect();
        assert_eq!(bot_ids, vec!["bot_fixture_chief", "bot_fixture_helper"]);
        assert_eq!(boot["archivedBots"][0]["id"], "bot_fixture_archived");
        assert_eq!(boot["thread"]["threadId"], "thread_fixture_chief");
        assert_eq!(boot["firstBotDue"], false);
        assert_eq!(boot["spaces"][0]["id"], "space_fixture");
        assert!(boot.get("botSpaceId").is_none());

        let boot_helper = call(
            &store,
            &who,
            "",
            "bootstrap",
            json!({"botId": "bot_fixture_helper"}),
        );
        assert_eq!(boot_helper["thread"]["threadId"], "thread_fixture_helper");
        assert_eq!(
            boot_helper["thread"]["messages"][0]["id"],
            "msg_fixture_helper_1"
        );
    }

    #[test]
    fn preferences_update_and_adopt_timezone() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let err = call_err(&store, &who, "preferences", "update", json!({}));
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &who,
            "preferences",
            "update",
            json!({"chatPreferences": {}}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &who,
            "preferences",
            "update",
            json!({"timezone": "NoSuchZone"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &who,
            "preferences",
            "update",
            json!({"labToggle": {"feature": "nope", "enabled": true}}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let me = call(
            &store,
            &who,
            "preferences",
            "update",
            json!({
                "locale": "de",
                "timezone": "Europe/Berlin",
                "botAvatarSet": "rakazo",
                "chatPreferences": {"streamReplies": false},
                "labToggle": {"feature": "board", "enabled": true},
                "avatarStyle": "robot"
            }),
        );
        assert_eq!(me["locale"], "de");
        assert_eq!(me["timezone"], "Europe/Berlin");
        assert_eq!(me["botAvatarSet"], "rakazo");
        assert_eq!(me["chatPreferences"]["streamReplies"], false);
        assert_eq!(me["labs"], json!(["board"]));
        assert_eq!(me["ticketBoardEnabled"], true);

        // adoptTimezone never replaces a saved choice.
        let me = call(
            &store,
            &who,
            "preferences",
            "adoptTimezone",
            json!({"timezone": "Asia/Tokyo"}),
        );
        assert_eq!(me["timezone"], "Europe/Berlin");

        // Fresh user: adopt fills the null slot once.
        let fresh = actor("user_new", "space_new");
        let me = call(
            &store,
            &fresh,
            "preferences",
            "adoptTimezone",
            json!({"timezone": "Asia/Tokyo"}),
        );
        assert_eq!(me["timezone"], "Asia/Tokyo");
        let me = call(
            &store,
            &fresh,
            "preferences",
            "adoptTimezone",
            json!({"timezone": "UTC"}),
        );
        assert_eq!(me["timezone"], "Asia/Tokyo");

        // Explicit null clears on update.
        let me = call(
            &store,
            &fresh,
            "preferences",
            "update",
            json!({"timezone": null}),
        );
        assert_eq!(me["timezone"], Value::Null);
    }

    #[test]
    fn timezone_preference_syncs_billing_spending_window() {
        use chrono::Datelike as _;

        use crate::rpc_billing2::Billing2Store;

        let billing = std::sync::Arc::new(Billing2Store::new_seeded());
        let store = AccountStore::new_seeded()
            .with_billing_timezones(std::sync::Arc::clone(&billing));
        let who = actor("user_tzsync", "space_tzsync");

        // Kathmandu month boundary relative to real now (fixed +05:45,
        // no DST): payments 1ms before and exactly at the boundary.
        let offset_ms = (5 * 60 + 45) * 60_000i64;
        let shifted =
            chrono::DateTime::from_timestamp_millis(chrono::Utc::now().timestamp_millis() + offset_ms)
                .unwrap();
        let boundary_ms = chrono::NaiveDate::from_ymd_opt(shifted.year(), shifted.month(), 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - offset_ms;
        let fmt = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        };
        billing
            .dispatch(
                &who,
                "spendingLimit",
                "set",
                &json!({"limit": {"amount": 5000, "currency": "usd", "period": "month"}}),
            )
            .unwrap();
        billing.seed_payment(
            who.user_id.as_str(),
            "shop.example",
            100,
            "usd",
            "bot_tz",
            &fmt(boundary_ms - 1),
        );
        billing.seed_payment(
            who.user_id.as_str(),
            "shop.example",
            200,
            "usd",
            "bot_tz",
            &fmt(boundary_ms),
        );
        let spent = |billing: &Billing2Store| {
            billing
                .dispatch(&who, "spendingLimit", "get", &json!({}))
                .unwrap()["spent"]
                .as_i64()
                .unwrap()
        };
        assert_eq!(spent(&billing), 0, "UTC window excludes both payments");
        call(
            &store,
            &who,
            "preferences",
            "update",
            json!({"timezone": "Asia/Kathmandu"}),
        );
        assert_eq!(
            spent(&billing),
            200,
            "pref sync moves the window: at-boundary payment counts"
        );
    }

    #[test]
    fn ai_consent_allow_decline_revoke() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let status = call(&store, &who, "aiConsent", "status", json!({}));
        assert_eq!(status["version"], AI_DISCLOSURE_VERSION);
        let recipients = status["recipients"].as_array().unwrap();
        assert_eq!(recipients.len(), 4);
        let required_key = recipients[0]["key"].as_str().unwrap().to_owned();
        let optional_key = recipients[1]["key"].as_str().unwrap().to_owned();
        assert_eq!(recipients[0]["use"], "model");
        assert!(recipients[0].get("optional").is_none());
        assert_eq!(recipients[1]["optional"], true);
        assert_eq!(recipients[1]["declined"], false);
        assert_eq!(recipients[2]["use"], "memory");
        assert_eq!(recipients[3]["use"], "voice");
        let scope = status["scope"].as_str().unwrap().to_owned();

        // Empty keys are a validation error, unknown keys a conflict.
        let err = call_err(
            &store,
            &who,
            "aiConsent",
            "allow",
            json!({"scope": scope, "version": AI_DISCLOSURE_VERSION, "keys": []}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &who,
            "aiConsent",
            "allow",
            json!({"scope": "stale", "version": AI_DISCLOSURE_VERSION, "keys": [required_key]}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "AI data sharing changed. Review it again.");

        let allowed = call(
            &store,
            &who,
            "aiConsent",
            "allow",
            json!({"scope": scope, "version": AI_DISCLOSURE_VERSION, "keys": [required_key]}),
        );
        assert_eq!(allowed["recipients"][0]["allowed"], true);

        // Decline only accepts optional recipients.
        let err = call_err(
            &store,
            &who,
            "aiConsent",
            "decline",
            json!({"scope": scope, "version": AI_DISCLOSURE_VERSION, "keys": [required_key]}),
        );
        assert_eq!(err.code, "CONFLICT");
        let ok = call(
            &store,
            &who,
            "aiConsent",
            "decline",
            json!({"scope": scope, "version": AI_DISCLOSURE_VERSION, "keys": [optional_key]}),
        );
        assert_eq!(ok["ok"], true);
        let status = call(&store, &who, "aiConsent", "status", json!({}));
        assert_eq!(status["recipients"][1]["declined"], true);

        // Allow clears the decline; revoke-all resets both sets.
        call(
            &store,
            &who,
            "aiConsent",
            "allow",
            json!({"scope": scope, "version": AI_DISCLOSURE_VERSION, "keys": [optional_key]}),
        );
        let status = call(&store, &who, "aiConsent", "status", json!({}));
        assert_eq!(status["recipients"][1]["allowed"], true);
        assert_eq!(status["recipients"][1]["declined"], false);
        let revoked = call(&store, &who, "aiConsent", "revoke", json!({"key": null}));
        assert_eq!(revoked["recipients"][0]["allowed"], false);

        // uses filter narrows the disclosure.
        let models_only = call(
            &store,
            &who,
            "aiConsent",
            "status",
            json!({"uses": ["model"]}),
        );
        assert_eq!(models_only["recipients"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn analytics_screen_and_sign_in_step() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let ok = call(
            &store,
            &who,
            "analytics",
            "screen",
            json!({"screen": "home", "surface": "web"}),
        );
        assert_eq!(ok["ok"], true);
        let err = call_err(
            &store,
            &who,
            "analytics",
            "screen",
            json!({"screen": "nope", "surface": "web"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &who,
            "analytics",
            "screen",
            json!({"screen": "home", "surface": "web", "extra": 1}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let ok = call(
            &store,
            &who,
            "analytics",
            "modelSignInStep",
            json!({"loginId": "login_fixture", "step": "page_opened"}),
        );
        assert_eq!(ok["ok"], true);
        // Unknown login still answers ok without capturing (TS bestEffort).
        let ok = call(
            &store,
            &who,
            "analytics",
            "modelSignInStep",
            json!({"loginId": "login_unknown", "step": "code_copied"}),
        );
        assert_eq!(ok["ok"], true);
        let captured = store.captured_events();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0]["name"], "screen_viewed");
        assert_eq!(captured[1]["name"], "model_sign_in_step");
    }

    #[test]
    fn api_keys_lifecycle_and_identity_gate() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let err = call_err(&store, &who, "apiKeys", "create", json!({"name": "  "}));
        assert_eq!(err.code, "BAD_REQUEST");

        let created = call(&store, &who, "apiKeys", "create", json!({"name": "CLI"}));
        assert!(created["key"].as_str().unwrap().starts_with("rkz_"));
        assert_eq!(created["name"], "CLI");
        assert_eq!(created["lastUsedAt"], Value::Null);
        let id = created["id"].as_str().unwrap().to_owned();

        let list = call(&store, &who, "apiKeys", "list", Value::Null);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert!(list[0].get("key").is_none());

        // Unconfirmed identity refuses before minting.
        let stranger = actor("user_stranger", FIXTURE_SPACE);
        let err = call_err(
            &store,
            &stranger,
            "apiKeys",
            "create",
            json!({"name": "Nope"}),
        );
        assert_eq!(err.code, "IDENTITY_CONFIRMATION_REQUIRED");
        assert_eq!(err.status, 403);

        let ok = call(&store, &who, "apiKeys", "revoke", json!({"id": id}));
        assert_eq!(ok["ok"], true);
        let err = call_err(
            &store,
            &who,
            "apiKeys",
            "revoke",
            json!({"id": "key_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Not Found");

        let page = call(&store, &who, "apiKeys", "settingsPage", Value::Null);
        assert_eq!(page["url"], format!("{WEB_ORIGIN}/account/api-keys"));
    }

    #[test]
    fn api_keys_cap_conflicts_at_fifty() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        for n in 0..MAX_API_KEYS_PER_ACCOUNT {
            call(
                &store,
                &who,
                "apiKeys",
                "create",
                json!({"name": format!("k{n}")}),
            );
        }
        let err = call_err(
            &store,
            &who,
            "apiKeys",
            "create",
            json!({"name": "one too many"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "Delete a key before adding another");
    }

    #[test]
    fn audit_events_owner_member_and_filters() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let page = call(&store, &who, "audit", "events", json!({}));
        let ids: Vec<&str> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["audit_fixture_3", "audit_fixture_2", "audit_fixture_1"]
        );
        assert_eq!(page["nextCursor"], Value::Null);

        let page = call(&store, &who, "audit", "events", json!({"limit": 2}));
        assert_eq!(page["events"].as_array().unwrap().len(), 2);
        assert_eq!(page["nextCursor"], "audit_fixture_2");
        let page2 = call(
            &store,
            &who,
            "audit",
            "events",
            json!({"limit": 2, "cursor": "audit_fixture_2"}),
        );
        assert_eq!(page2["events"][0]["id"], "audit_fixture_1");
        assert_eq!(page2["nextCursor"], Value::Null);

        let page = call(
            &store,
            &who,
            "audit",
            "events",
            json!({"action": "tool.call"}),
        );
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["actorType"], "bot");

        let err = call_err(&store, &who, "audit", "events", json!({"limit": 0}));
        assert_eq!(err.code, "BAD_REQUEST");
        let empty = call(
            &store,
            &who,
            "audit",
            "events",
            json!({"cursor": "audit_missing"}),
        );
        assert_eq!(empty["events"].as_array().unwrap().len(), 0);

        // Plain member reads only their own events; outsider is forbidden.
        let member = actor("user_member", FIXTURE_SPACE);
        store.seed_membership(FIXTURE_ORG, "user_member", "member");
        let page = call(&store, &member, "audit", "events", json!({}));
        assert_eq!(page["events"].as_array().unwrap().len(), 0);
        let outsider = actor("user_outsider", FIXTURE_SPACE);
        let err = call_err(&store, &outsider, "audit", "events", json!({}));
        assert_eq!(err.code, "FORBIDDEN");
        assert_eq!(err.status, 403);
    }

    #[test]
    fn onboarding_flow_choice_and_dismiss() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let first = call(&store, &who, "onboarding", "firstBot", Value::Null);
        assert_eq!(first["botId"], "bot_fixture_chief");

        let started = call(
            &store,
            &who,
            "onboarding",
            "start",
            json!({"botId": "bot_fixture_chief"}),
        );
        assert_eq!(started["firstBot"], true);
        let started = call(
            &store,
            &who,
            "onboarding",
            "start",
            json!({"botId": "bot_fixture_helper"}),
        );
        assert_eq!(started["firstBot"], false);
        let err = call_err(
            &store,
            &who,
            "onboarding",
            "start",
            json!({"botId": "bot_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        // promptFocus posts once; the helper thread already has a user turn.
        call(
            &store,
            &who,
            "onboarding",
            "promptFocus",
            json!({"botId": "bot_fixture_helper"}),
        );
        assert_eq!(store.thread_messages("thread_fixture_helper").len(), 1);
        call(
            &store,
            &who,
            "onboarding",
            "promptFocus",
            json!({"botId": "bot_fixture_chief"}),
        );
        call(
            &store,
            &who,
            "onboarding",
            "promptFocus",
            json!({"botId": "bot_fixture_chief"}),
        );
        let chief = store.thread_messages("thread_fixture_chief");
        assert_eq!(chief.len(), 1);
        match &chief[0].blocks[0] {
            MessageBlock::Choice {
                question, options, ..
            } => {
                assert_eq!(question, "What do you want me on first?");
                assert_eq!(options.len(), 4);
            }
            other => panic!("expected choice block, got {other:?}"),
        }

        let err = call_err(
            &store,
            &who,
            "onboarding",
            "choose",
            json!({"botId": "bot_fixture_chief", "optionId": "nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let ok = call(
            &store,
            &who,
            "onboarding",
            "choose",
            json!({"botId": "bot_fixture_chief", "optionId": "inbox"}),
        );
        assert_eq!(ok["ok"], true);
        let chief = store.thread_messages("thread_fixture_chief");
        assert_eq!(chief.len(), 3);
        match &chief[0].blocks[0] {
            MessageBlock::Choice { answer_id, .. } => {
                assert_eq!(answer_id.as_deref(), Some("inbox"));
            }
            other => panic!("expected answered choice, got {other:?}"),
        }

        // Dismiss after answering is a no-op ok.
        let ok = call(
            &store,
            &who,
            "onboarding",
            "dismissFocus",
            json!({"botId": "bot_fixture_chief"}),
        );
        assert_eq!(ok["ok"], true);
        assert_eq!(store.thread_messages("thread_fixture_chief").len(), 3);

        let err = call_err(
            &store,
            &who,
            "onboarding",
            "appConnected",
            json!({"botId": "bot_missing", "provider": "slack"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let ok = call(
            &store,
            &who,
            "onboarding",
            "appConnected",
            json!({"botId": "bot_fixture_chief", "provider": "slack"}),
        );
        assert_eq!(ok["ok"], true);
    }

    #[test]
    fn onboarding_checklist_and_survey() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let checklist = call(&store, &who, "onboarding", "checklist", Value::Null);
        assert_eq!(checklist["eligible"], true);
        assert_eq!(checklist["creditsEnabled"], false);
        let steps = checklist["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0]["id"], "first_message");
        assert_eq!(steps[0]["completed"], true);
        assert_eq!(steps[1]["completed"], false);
        assert_eq!(steps[3]["id"], "second_bot");
        assert_eq!(steps[3]["completed"], true);
        assert_eq!(checklist["totalRewardCents"], 0);

        let outsider = actor("user_new", "space_new");
        let checklist = call(&store, &outsider, "onboarding", "checklist", Value::Null);
        assert_eq!(checklist["eligible"], false);
        assert_eq!(checklist["steps"].as_array().unwrap().len(), 0);

        // teamSize is kept only when the survey asks it (work/both).
        let ok = call(
            &store,
            &who,
            "onboarding",
            "signupSurvey",
            json!({"use": "personal", "teamSize": "2-10", "reason": "  testing  "}),
        );
        assert_eq!(ok["ok"], true);
        let saved = store.ensure_user(&who).signup_survey.expect("survey saved");
        assert_eq!(saved.reason.as_deref(), Some("testing"));
        assert!(saved.team_size.is_none());
        let ok = call(
            &store,
            &who,
            "onboarding",
            "signupSurvey",
            json!({"use": "work", "teamSize": "11-50"}),
        );
        assert_eq!(ok["ok"], true);
        let saved = store.ensure_user(&who).signup_survey.expect("survey saved");
        assert!(saved.team_size.is_some());
    }

    #[test]
    fn export_bot_and_account_token() {
        let store = AccountStore::new_seeded();
        let who = fixture();
        let manifest = call(
            &store,
            &who,
            "export",
            "bot",
            json!({"botId": "bot_fixture_helper"}),
        );
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["bot"]["name"], "Helper");
        assert_eq!(manifest["history"].as_array().unwrap().len(), 1);
        let err = call_err(
            &store,
            &who,
            "export",
            "bot",
            json!({"botId": "bot_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let token = call(&store, &who, "export", "accountToken", Value::Null);
        assert!(token["token"].as_str().unwrap().starts_with("export_"));
        let stranger = actor("user_stranger", FIXTURE_SPACE);
        let err = call_err(&store, &stranger, "export", "accountToken", Value::Null);
        assert_eq!(err.code, "IDENTITY_CONFIRMATION_REQUIRED");

        let page = call(&store, &who, "export", "accountPage", Value::Null);
        assert!(
            page["url"]
                .as_str()
                .unwrap()
                .ends_with("/account-data/export")
        );
        assert!(
            page["importUrl"]
                .as_str()
                .unwrap()
                .ends_with("/account-data/import")
        );
    }

    #[test]
    fn unknown_procedure_is_typed_not_found() {
        let store = AccountStore::new_seeded();
        let err = call_err(&store, &fixture(), "nope", "missing", json!({}));
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
    }

    #[tokio::test]
    async fn http_envelope_round_trip_and_health_open_under_guard() {
        use crate::auth_guard::{ActorResolver, SignedInGuard};
        let guarded = router_with_guard(
            Arc::new(AccountStore::new_seeded()),
            SignedInGuard::new(ActorResolver::none()),
        );
        let health = guarded
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/health")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), axum::http::StatusCode::OK);
        let me = guarded
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/me")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me.status(), axum::http::StatusCode::UNAUTHORIZED);

        let open = router();
        let response = open
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/aiConsent/status")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn http_error_envelope_is_json_wrapped() {
        // F1 (this module): TS errors are `{"json": {code, message, status}}`
        // (router.test.ts:631; mobile reads parsed.json at api.ts:807).
        let open = router();
        let response = open
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/aiConsent/allow")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["code"], "BAD_REQUEST");
        assert_eq!(body["json"]["status"], 400);
        assert!(body["json"]["message"].is_string());
        assert!(body["code"].is_null(), "bare error fields must be gone");
    }
}
