//! The telephony provider contract (MTG-16 step 2) and the
//! phone-call vocabulary. TS sources:
//! `packages/adapter-kit/src/telephony.ts` (provider, media
//! codec), `packages/contracts/src/phone-calls/phone-calls.ts`
//! (statuses, facts, lines). Object-safe: boxed futures, owned
//! arguments, a per-call deadline instead of an abort signal.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// One boxed provider future.
pub type TelephonyFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where a call's audio goes: a WebSocket URL on this deployment,
/// plus values it echoes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneStreamTarget {
    pub url: String,
    pub parameters: Vec<(String, String)>,
}

/// A call to place. `from` is a number the account owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacePhoneCallRequest {
    pub from: String,
    pub to: String,
    pub stream: PhoneStreamTarget,
    pub status_url: String,
    pub time_limit_seconds: i32,
    pub ring_seconds: i32,
}

/// What a status callback says about a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    Ringing,
    Answered,
    Completed,
    Busy,
    NoAnswer,
    Failed,
    Canceled,
}

impl ObservationStatus {
    pub fn is_ended(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Busy | Self::NoAnswer | Self::Failed | Self::Canceled
        )
    }
}

/// One provider observation of a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneCallObservation {
    pub external_id: String,
    pub status: ObservationStatus,
    pub duration_seconds: Option<i64>,
}

/// One message from a call's media socket, in provider-neutral form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneMediaEvent {
    Start {
        stream_id: String,
        call_external_id: String,
        parameters: Vec<(String, String)>,
    },
    /// Base64 G.711 μ-law at 8 kHz from the far end.
    Audio {
        payload: String,
    },
    /// A key the far end pressed.
    Keys {
        digits: String,
    },
    Stop,
}

/// Reads and writes the provider's media socket messages.
pub trait PhoneMediaCodec: Send + Sync {
    fn parse(&self, message: &str) -> Option<PhoneMediaEvent>;
    /// Base64 G.711 μ-law at 8 kHz to play on the call.
    fn audio(&self, stream_id: &str, payload: &str) -> String;
    /// Drops audio queued for playback.
    fn clear(&self, stream_id: &str) -> String;
    /// Sends key presses (0-9, *, #) as tones on the call.
    fn keys(&self, stream_id: &str, digits: &str) -> String;
}

/// A bought number: the provider's id and the E.164 number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoughtNumber {
    pub external_id: String,
    pub number: String,
}

/// Outcome of a status-callback verification.
#[derive(Clone, Debug, PartialEq)]
pub enum WebhookVerdict {
    Observation(PhoneCallObservation),
    Ignored,
    Invalid,
}

/// A deployment-wide phone network account. The deployment owns
/// the numbers; each user who places a call gets one of their
/// own, bought when their first call is approved. Errors carry
/// the HTTP status and the provider's numeric code only, never
/// its message text.
pub trait TelephonyProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn offline(&self) -> bool;
    fn media(&self) -> &dyn PhoneMediaCodec;
    /// Buys a voice number; calls to it fetch `voice_url`.
    fn buy_number<'a>(
        &'a self,
        voice_url: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<BoughtNumber, String>>;
    fn release_number<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>>;
    fn place_call<'a>(
        &'a self,
        request: PlacePhoneCallRequest,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<String, String>>;
    /// Points a live call's audio at a new stream without
    /// hanging up, e.g. after a process stops.
    fn redirect_call<'a>(
        &'a self,
        external_id: String,
        stream: PhoneStreamTarget,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>>;
    fn hang_up<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<(), String>>;
    /// What a live call is doing now, or `None` once the
    /// provider no longer knows it.
    fn get_call<'a>(
        &'a self,
        external_id: String,
        deadline: Duration,
    ) -> TelephonyFuture<'a, Result<Option<PhoneCallObservation>, String>>;
    /// The response that answers a call to one of the numbers:
    /// a spoken message, then hang up.
    fn inbound_response(&self, message: &str) -> (String, String);
    /// Checks a status callback. `url` is the full URL the
    /// provider was given, because some providers sign it.
    fn verify_webhook(
        &self,
        url: &str,
        body: &str,
        signature: Option<&str>,
    ) -> WebhookVerdict;
}

/// A call a bot places to a business for its user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Dialing,
    Connected,
    OnHold,
    Ended,
}

impl CallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dialing => "dialing",
            Self::Connected => "connected",
            Self::OnHold => "on_hold",
            Self::Ended => "ended",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "dialing" => Self::Dialing,
            "connected" => Self::Connected,
            "on_hold" => Self::OnHold,
            "ended" => Self::Ended,
            _ => return None,
        })
    }
}

/// Why a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallEndReason {
    Completed,
    NoAnswer,
    Busy,
    Failed,
    EndedByUser,
    TimeLimit,
}

impl CallEndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NoAnswer => "no_answer",
            Self::Busy => "busy",
            Self::Failed => "failed",
            Self::EndedByUser => "ended_by_user",
            Self::TimeLimit => "time_limit",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "completed" => Self::Completed,
            "no_answer" => Self::NoAnswer,
            "busy" => Self::Busy,
            "failed" => Self::Failed,
            "ended_by_user" => Self::EndedByUser,
            "time_limit" => Self::TimeLimit,
            _ => return None,
        })
    }
}

/// A fact the user approved the call agent to say, such as a
/// name or an order number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneCallFact {
    pub label: String,
    pub value: String,
}

/// Who a transcript line is from. `party` is whoever the call
/// reached, so their words are outside text; `user` is an
/// instruction the owner sent during the call; `note` is the
/// call agent's own record of an action such as pressing keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineSpeaker {
    Agent,
    Party,
    User,
    Note,
}

impl LineSpeaker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Party => "party",
            Self::User => "user",
            Self::Note => "note",
        }
    }
}

/// One line of a call's transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneCallLine {
    pub speaker: LineSpeaker,
    pub text: String,
    /// Milliseconds since the call connected, or since it was
    /// placed before it connected.
    pub at_ms: i64,
}

/// The most transcript lines a call keeps; later lines are dropped.
pub const PHONE_CALL_MAX_LINES: usize = 600;

/// Deployment caps (TS `telephonyLimits` in
/// `telephony-provider.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelephonyLimits {
    pub max_numbers: u32,
    pub daily_calls: u32,
    pub max_call_minutes: u32,
}

fn positive_integer(value: Option<String>, fallback: u32) -> u32 {
    let Some(raw) = value else { return fallback };
    let raw = raw.trim();
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return fallback;
    }
    raw.parse::<u32>().ok().filter(|v| *v > 0).unwrap_or(fallback)
}

/// `TELEPHONY_MAX_NUMBERS` (50), `TELEPHONY_DAILY_CALLS` (10),
/// `TELEPHONY_MAX_CALL_MINUTES` (60).
pub fn telephony_limits(env: &dyn Fn(&str) -> Option<String>) -> TelephonyLimits {
    TelephonyLimits {
        max_numbers: positive_integer(env("TELEPHONY_MAX_NUMBERS"), 50),
        daily_calls: positive_integer(env("TELEPHONY_DAILY_CALLS"), 10),
        max_call_minutes: positive_integer(env("TELEPHONY_MAX_CALL_MINUTES"), 60),
    }
}
