//! `PhoneCallService` (MTG-16): placing a call, following its
//! status, ending it, and waking the bot with the outcome.
//! TS source: `phone-call-service.ts`. Refusals the tool can
//! report come back as values; storage failures are errors.
//! Provider errors carry status and number only, never the
//! provider's message text (H26).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::phone_numbers::{callable_number, display_phone_number};
use rakazo_core::telephony::{
    CallEndReason, ObservationStatus, PhoneCallFact, TelephonyLimits, TelephonyProvider,
};
use crate::phone_calls as repo;
use crate::queue::PgJobQueue;

use rakazo_adapters::telephony_core::{configured_telephony, configured_telephony_spaces};




/// Routes of the phone-call surface (TS `PHONE_CALL_ROUTES`).
/// What a caller to one of the deployment's numbers hears.
pub const PHONE_LINE_INBOUND_MESSAGE: &str =
    "This number only places calls for an assistant and cannot take calls. Goodbye.";

pub const MEDIA_ROUTE: &str = "/api/phone-calls/media";
pub const STATUS_ROUTE: &str = "/api/phone-calls/events";
pub const INBOUND_ROUTE: &str = "/api/phone-calls/inbound";

/// How long a holder's lease outlives its last renewal.
pub const PHONE_CALL_LEASE_MS: i64 = 30_000;

const RECOVER_MARGIN_MS: i64 = 15_000;

/// When the next recover job is due (+45 s).
pub fn recover_at(now: DateTime<Utc>) -> DateTime<Utc> {
    now + chrono::Duration::milliseconds(PHONE_CALL_LEASE_MS + RECOVER_MARGIN_MS)
}

pub(crate) const RING_SECONDS: i32 = 45;
pub(crate) const MAX_FACTS: usize = 12;
pub(crate) const PLACE_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const CALL_DEADLINE: Duration = Duration::from_secs(15);

/// Why a service call failed. `NotFound` and the conflicts map
/// to the client errors of H18/H19; provider failures carry
/// only the provider's status-shaped text.
#[derive(Debug)]
pub enum PhoneCallError {
    Storage(crate::error::DbError),
    /// "That call was not found."
    NotFound,
    /// "The call has ended."
    ConflictEnded,
    /// "The call has ended or its transcript is full."
    ConflictFull,
    /// A telephony provider failure (status and code only).
    Provider(String),
}

impl From<sqlx::Error> for PhoneCallError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl From<crate::error::DbError> for PhoneCallError {
    fn from(error: crate::error::DbError) -> Self {
        Self::Storage(error)
    }
}

impl std::fmt::Display for PhoneCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "phone call storage: {error}"),
            Self::NotFound => write!(formatter, "That call was not found."),
            Self::ConflictEnded => write!(formatter, "The call has ended."),
            Self::ConflictFull => write!(formatter, "The call has ended or its transcript is full."),
            Self::Provider(text) => write!(formatter, "{text}"),
        }
    }
}

impl std::error::Error for PhoneCallError {}

/// The approved place_call input, normalized: what the
/// approval card shows is exactly what is called (H6, H7).
#[derive(Clone, Debug, PartialEq)]
pub struct PlaceCallInput {
    pub to: String,
    pub name: String,
    pub goal: String,
    pub facts: Vec<PhoneCallFact>,
    pub language: Option<String>,
}

/// Who places and owns a call: the run acting for its person.
#[derive(Clone, Debug)]
pub struct PlaceCallRun {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub thread_id: String,
}

/// The call's owner, acted for by its card (H17-H19).
#[derive(Clone, Debug)]
pub struct PhoneCallActor {
    pub user_id: String,
    pub space_id: String,
}

/// What placing a call settled to.
#[derive(Clone, Debug)]
pub enum PlaceOutcome {
    Placed {
        call_id: String,
        status: String,
    },
    /// A refusal the bot should hear, never a thrown error.
    Refused(String),
}

pub type ServiceResult<T> = Result<T, PhoneCallError>;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// TS `sliceWellFormed(text, n)`: the longest prefix within
/// `n` UTF-16 units that does not split a surrogate pair.
pub fn slice_well_formed(text: &str, max_units: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > max_units {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn trimmed_field(args: &Value, key: &str, max_units: usize) -> Option<String> {
    let raw = args.get(key)?.as_str()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || utf16_len(trimmed) > max_units {
        return None;
    }
    Some(trimmed.to_owned())
}

/// TS `canonicalPlaceCall`: strict lengths and trims, then the
/// callable-number rule. The error text is word for word.
pub fn canonical_place_call(args: &Value) -> Result<PlaceCallInput, String> {
    let object = args
        .as_object()
        .ok_or_else(|| "place_call needs to, name, goal, and at most 12 facts as {label, value}.".to_owned())?;
    let invalid = || "place_call needs to, name, goal, and at most 12 facts as {label, value}.".to_owned();
    let to = trimmed_field(args, "to", 40).ok_or_else(invalid)?;
    let name = trimmed_field(args, "name", 80).ok_or_else(invalid)?;
    let goal = trimmed_field(args, "goal", 600).ok_or_else(invalid)?;
    let mut facts = Vec::new();
    if let Some(raw_facts) = object.get("facts") {
        let list = raw_facts.as_array().ok_or_else(invalid)?;
        if list.len() > MAX_FACTS {
            return Err(invalid());
        }
        for entry in list {
            let label = trimmed_field(entry, "label", 60).ok_or_else(invalid)?;
            let value = trimmed_field(entry, "value", 200).ok_or_else(invalid)?;
            facts.push(PhoneCallFact { label, value });
        }
    }
    let language = match object.get("language") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let units = utf16_len(trimmed);
            let ok = (2..=35).contains(&units)
                && trimmed
                    .chars()
                    .all(|c| c.is_alphabetic() || c == ' ' || c == '-');
            if !ok {
                return Err(invalid());
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(invalid()),
    };
    let to = callable_number(&to)?;
    Ok(PlaceCallInput {
        to,
        name,
        goal,
        facts,
        language,
    })
}

/// Lines for the approval card: who is called, what for, and
/// what it may say (TS `placeCallCardSummary`).
pub fn place_call_card_summary(
    input: &PlaceCallInput,
    max_call_minutes: u32,
    new_line: bool,
) -> (String, Vec<String>) {
    let mut lines = vec![format!("Goal: {}", input.goal)];
    if let Some(language) = &input.language {
        lines.push(format!("Speaks {language}"));
    }
    for fact in &input.facts {
        lines.push(format!("May share {}: {}", fact.label, fact.value));
    }
    lines.push("Says it is an AI assistant calling for you. The call is transcribed.".to_owned());
    lines.push(format!("Hangs up after {max_call_minutes} minutes at most."));
    if new_line {
        lines.push("Sets up a phone number for your calls.".to_owned());
    }
    (
        format!("Call {} at {}?", input.name, display_phone_number(&input.to)),
        lines,
    )
}

/// The wake run's prompt (TS `phoneCallWakePrompt`).
pub fn phone_call_wake_prompt(call_id: &str, to_label: &str, reason: CallEndReason) -> String {
    format!(
        "Your phone call {call_id} to {to_label} ended ({}). Read it with read_phone_call, then tell the user the outcome and any next steps.",
        reason.as_str()
    )
}

pub(crate) fn ended_reason(status: ObservationStatus) -> CallEndReason {
    match status {
        ObservationStatus::Completed => CallEndReason::Completed,
        ObservationStatus::Busy => CallEndReason::Busy,
        ObservationStatus::NoAnswer => CallEndReason::NoAnswer,
        ObservationStatus::Failed | ObservationStatus::Canceled => CallEndReason::Failed,
        ObservationStatus::Ringing | ObservationStatus::Answered => CallEndReason::Failed,
    }
}

pub(crate) fn new_token() -> ServiceResult<String> {
    rakazo_auth::generate_session_token()
        .map_err(|error| PhoneCallError::Provider(format!("media token: {error}")))
}

/// Phone calls a bot places for its user: placing them,
/// following their status, ending them and waking the bot
/// with the outcome.
pub struct PhoneCallService {
    pub(crate) pool: PgPool,
    pub(crate) ring: Option<Arc<ContentKeyRing>>,
    pub(crate) queue: Arc<PgJobQueue>,
    pub(crate) telephony: Arc<dyn TelephonyProvider>,
    pub(crate) provider_id: String,
    pub(crate) public_origin: String,
    pub(crate) limits: TelephonyLimits,
    pub(crate) space_ids: Option<HashSet<String>>,
    /// Set once this deployment carries call audio (MTG-17);
    /// `place_call` is offered only while it stands (H5).
    pub(crate) bridge_ready: AtomicBool,
}

impl PhoneCallService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: PgPool,
        ring: Option<Arc<ContentKeyRing>>,
        queue: Arc<PgJobQueue>,
        telephony: Arc<dyn TelephonyProvider>,
        public_origin: String,
        limits: TelephonyLimits,
        space_ids: Option<HashSet<String>>,
    ) -> Self {
        let provider_id = telephony.provider_id().to_owned();
        Self {
            pool,
            ring,
            queue,
            telephony,
            provider_id,
            public_origin,
            limits,
            space_ids,
            bridge_ready: AtomicBool::new(false),
        }
    }

    /// TS `configuredPhoneCalls`: the deployment's service, or
    /// `None` when telephony is not configured. The public
    /// origin is the published inbound origin, else `API_URL`;
    /// it must be HTTPS except with the offline emulator.
    pub fn from_env(
        pool: PgPool,
        ring: Option<Arc<ContentKeyRing>>,
        queue: Arc<PgJobQueue>,
        env: &dyn Fn(&str) -> Option<String>,
        public_origin: Option<String>,
    ) -> Result<Option<Self>, String> {
        let Some(telephony) = configured_telephony(env)? else {
            return Ok(None);
        };
        let origin = public_origin
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                env("INGRESS_PUBLIC_URL")
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| {
                        env("RAKAZO_PUBLISHED_INBOUND_ORIGIN")
                            .filter(|value| !value.trim().is_empty())
                    })
                    .map(|value| value.trim().trim_end_matches('/').to_owned())
            })
            .or_else(|| env("API_URL").map(|value| value.trim().to_owned()).filter(|v| !v.is_empty()));
        let Some(origin) = origin else {
            return Err("Phone calls need API_URL or the public ingress at an HTTPS address".to_owned());
        };
        if !telephony.offline() && !origin.starts_with("https://") {
            return Err("Phone calls need API_URL or the public ingress at an HTTPS address".to_owned());
        }
        let limits = rakazo_core::telephony::telephony_limits(env);
        let space_ids = configured_telephony_spaces(telephony.as_ref(), env);
        Ok(Some(Self::new(
            pool, ring, queue, telephony, origin, limits, space_ids,
        )))
    }

    /// Whether the audio bridge is mounted in this deployment.
    pub fn set_bridge_ready(&self, ready: bool) {
        self.bridge_ready.store(ready, Ordering::SeqCst);
    }

    pub fn bridge_ready(&self) -> bool {
        self.bridge_ready.load(Ordering::SeqCst)
    }

    /// Whether calls are offered in this space (H2).
    pub fn enabled(&self, space_id: &str) -> bool {
        match &self.space_ids {
            None => true,
            Some(ids) => ids.contains(space_id),
        }
    }

    pub fn limits(&self) -> TelephonyLimits {
        self.limits
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn telephony(&self) -> &Arc<dyn TelephonyProvider> {
        &self.telephony
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn ring(&self) -> Option<&Arc<ContentKeyRing>> {
        self.ring.as_ref()
    }

    pub(crate) fn ring_ref(&self) -> repo::Ring<'_> {
        self.ring.as_ref()
    }

    pub fn stream_url(&self) -> String {
        join_origin_ws(&self.public_origin, MEDIA_ROUTE)
    }

    pub fn status_url(&self) -> String {
        join_origin(&self.public_origin, STATUS_ROUTE)
    }

    pub fn inbound_url(&self) -> String {
        join_origin(&self.public_origin, INBOUND_ROUTE)
    }

    /// Whether the user still needs a number bought before
    /// their first call.
    pub async fn needs_line(&self, user_id: &str) -> ServiceResult<bool> {
        let mut conn = self.pool.acquire().await?;
        let line = repo::find_line(&mut conn, user_id, &self.provider_id).await?;
        Ok(line.is_none())
    }
}

/// A call as its bot reads it (H22).
#[derive(Clone, Debug)]
pub struct BotCallView {
    pub call_id: String,
    pub to: String,
    pub goal: String,
    pub status: String,
    pub end_reason: Option<String>,
    pub outcome: Option<String>,
    pub duration_seconds: Option<i64>,
    pub transcript: Vec<String>,
}

pub(crate) fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8usize, 13, 18, 23].iter().all(|&i| bytes[i] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| [8usize, 13, 18, 23].contains(&i) || b.is_ascii_hexdigit())
}

pub(crate) fn storage_of(error: crate::run_history::HistoryError) -> crate::error::DbError {
    match error {
        crate::run_history::HistoryError::Storage(inner) => inner.into(),
        other => crate::error::DbError::Message(other.to_string()),
    }
}

pub(crate) fn join_origin(origin: &str, route: &str) -> String {
    format!("{}{}", origin.trim_end_matches('/'), route)
}

pub(crate) fn join_origin_ws(origin: &str, route: &str) -> String {
    let trimmed = origin.trim_end_matches('/');
    let ws = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_owned()
    };
    format!("{ws}{route}")
}
