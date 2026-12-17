//! TS source: ~/projects/rakazo/packages/contracts/src/ids.ts
//! Port of `Id`, `IsoDate`, `Actor`, `RunStatus`, `ThinkingLevel`, `ComputerMode`,
//! `ReplyMode`, `ConversationMode`, `MemoryScope`, and `SandboxKind`.
//! Wire shapes match the Zod schemas exactly.

use std::fmt;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use validator::{Validate, ValidationError, ValidationErrors};

/// Postgres stores no NUL byte in text, so identifiers and exact lookup
/// filters never contain one.
pub const NO_NUL_MESSAGE: &str = "Must not contain a NUL byte";

pub fn has_no_nul_byte(value: &str) -> bool {
    !value.contains('\0')
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdError {
    #[error("Must not be empty")]
    Empty,
    #[error("Must not contain a NUL byte")]
    ContainsNul,
}

/// A non-empty string identifier with no NUL byte (Zod: `Id`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(String);

impl Id {
    pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdError::Empty);
        }
        if !has_no_nul_byte(&value) {
            return Err(IdError::ContainsNul);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}

impl TryFrom<String> for Id {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for Id {
    type Error = IdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value.to_owned())
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl Validate for Id {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if self.0.is_empty() {
            let mut error = ValidationError::new("length");
            error.message = Some("Must not be empty".into());
            let mut errors = ValidationErrors::new();
            errors.add("value", error);
            return Err(errors);
        }
        if !has_no_nul_byte(&self.0) {
            let mut error = ValidationError::new("nul_byte");
            error.message = Some(NO_NUL_MESSAGE.into());
            let mut errors = ValidationErrors::new();
            errors.add("value", error);
            return Err(errors);
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IsoDateError {
    #[error("Invalid ISO 8601 datetime with offset: {0}")]
    Invalid(String),
}

/// ISO 8601 datetime with UTC offset (Zod: `z.string().datetime({ offset: true })`).
/// The original string is kept so the wire form round-trips unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IsoDate(String);

impl IsoDate {
    pub fn new(value: impl Into<String>) -> Result<Self, IsoDateError> {
        let value = value.into();
        if parse_iso_offset(&value).is_err() {
            return Err(IsoDateError::Invalid(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn to_chrono(&self) -> DateTime<FixedOffset> {
        parse_iso_offset(&self.0).expect("IsoDate is validated at construction")
    }
}

fn parse_iso_offset(value: &str) -> Result<DateTime<FixedOffset>, chrono::ParseError> {
    DateTime::parse_from_rfc3339(value)
}

impl fmt::Display for IsoDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<IsoDate> for String {
    fn from(date: IsoDate) -> Self {
        date.0
    }
}

impl TryFrom<String> for IsoDate {
    type Error = IsoDateError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for IsoDate {
    type Error = IsoDateError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value.to_owned())
    }
}

impl Serialize for IsoDate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for IsoDate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl Validate for IsoDate {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if parse_iso_offset(&self.0).is_err() {
            let mut error = ValidationError::new("datetime");
            error.message = Some("Invalid ISO 8601 datetime with offset".into());
            let mut errors = ValidationErrors::new();
            errors.add("value", error);
            return Err(errors);
        }
        Ok(())
    }
}

/// A computer provider's id (Zod: `z.string().min(1)`). Opaque here: the
/// adapters own the list of providers, so a stored kind this build no
/// longer has still reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SandboxKind(String);

impl SandboxKind {
    pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdError::Empty);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SandboxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for SandboxKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SandboxKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl Validate for SandboxKind {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if self.0.is_empty() {
            let mut error = ValidationError::new("length");
            error.message = Some("Must not be empty".into());
            let mut errors = ValidationErrors::new();
            errors.add("value", error);
            return Err(errors);
        }
        Ok(())
    }
}

/// The signed-in actor (Zod: `ActorSchema`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub user_id: Id,
    pub space_id: Id,
    pub email: String,
    /// Deprecated wire field. App accounts have no deployment role; always false.
    pub is_deployment_owner: bool,
}

pub fn is_valid_email(value: &str) -> bool {
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    let local_ok = local.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '.' | '!'
                    | '#'
                    | '$'
                    | '%'
                    | '&'
                    | '\''
                    | '*'
                    | '+'
                    | '-'
                    | '/'
                    | '='
                    | '?'
                    | '^'
                    | '_'
                    | '`'
                    | '{'
                    | '|'
                    | '}'
                    | '~'
            )
    });
    if !local_ok {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    })
}

impl Validate for Actor {
    fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        errors.merge_self("userId", self.user_id.validate());
        errors.merge_self("spaceId", self.space_id.validate());
        if !is_valid_email(&self.email) {
            let mut error = ValidationError::new("email");
            error.message = Some("Invalid email".into());
            errors.add("email", error);
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Leased,
    Running,
    WaitingInput,
    WaitingTakeover,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

/// The effort a thinking model runs at when nothing chose one.
pub const DEFAULT_THINKING_LEVEL: ThinkingLevel = ThinkingLevel::Medium;

/// How a bot talks to people while it works: its written text, or only the messages it sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyMode {
    #[default]
    Chat,
    Messages,
}

/// One chat every member shares, or a private chat and memory for each member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationMode {
    #[default]
    Shared,
    Private,
}

/// `"member"` is one member's private memory with a bot whose chats are private.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Bot,
    User,
    Member,
}

/// TS `ComputerModeSchema` (computers/computer.ts): a team-shared computer or a per-bot dedicated one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerMode {
    Team,
    Dedicated,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire<T: serde::Serialize>(value: &T) -> String {
        serde_json::to_string(value).expect("serialize")
    }

    #[test]
    fn run_status_has_eight_variants_with_ts_wire_values() {
        let cases = [
            (RunStatus::Queued, "\"queued\""),
            (RunStatus::Leased, "\"leased\""),
            (RunStatus::Running, "\"running\""),
            (RunStatus::WaitingInput, "\"waiting_input\""),
            (RunStatus::WaitingTakeover, "\"waiting_takeover\""),
            (RunStatus::Completed, "\"completed\""),
            (RunStatus::Failed, "\"failed\""),
            (RunStatus::Cancelled, "\"cancelled\""),
        ];
        assert_eq!(cases.len(), 8);
        for (value, expected) in cases {
            assert_eq!(wire(&value), expected);
            let back: RunStatus = serde_json::from_str(expected).expect("deserialize");
            assert_eq!(back, value);
        }
        assert!(serde_json::from_str::<RunStatus>("\"unknown\"").is_err());
    }

    #[test]
    fn thinking_level_has_seven_variants_and_defaults_to_medium() {
        let values = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Xhigh,
            ThinkingLevel::Max,
        ];
        let expected = [
            "\"off\"",
            "\"minimal\"",
            "\"low\"",
            "\"medium\"",
            "\"high\"",
            "\"xhigh\"",
            "\"max\"",
        ];
        assert_eq!(values.len(), 7);
        for (value, want) in values.iter().zip(expected) {
            assert_eq!(wire(value), want);
            assert_eq!(serde_json::from_str::<ThinkingLevel>(want).unwrap(), *value);
        }
        assert_eq!(DEFAULT_THINKING_LEVEL, ThinkingLevel::Medium);
        assert_eq!(wire(&DEFAULT_THINKING_LEVEL), "\"medium\"");
    }

    #[test]
    fn reply_conversation_and_memory_modes_round_trip() {
        for (json, value) in [
            ("\"chat\"", serde_json::to_string(&ReplyMode::Chat).unwrap()),
            (
                "\"messages\"",
                serde_json::to_string(&ReplyMode::Messages).unwrap(),
            ),
        ] {
            assert_eq!(value, json);
        }
        assert_eq!(wire(&ConversationMode::Shared), "\"shared\"");
        assert_eq!(wire(&ConversationMode::Private), "\"private\"");
        assert_eq!(wire(&MemoryScope::Bot), "\"bot\"");
        assert_eq!(wire(&MemoryScope::User), "\"user\"");
        assert_eq!(wire(&MemoryScope::Member), "\"member\"");
        assert_eq!(
            serde_json::from_str::<MemoryScope>("\"member\"").unwrap(),
            MemoryScope::Member
        );
        assert_eq!(wire(&ComputerMode::Team), "\"team\"");
        assert_eq!(wire(&ComputerMode::Dedicated), "\"dedicated\"");
        assert_eq!(
            serde_json::from_str::<ComputerMode>("\"team\"").unwrap(),
            ComputerMode::Team
        );
    }

    #[test]
    fn id_rejects_empty_and_nul_and_round_trips() {
        assert_eq!(Id::new("").unwrap_err(), IdError::Empty);
        assert_eq!(Id::new("a\0b").unwrap_err(), IdError::ContainsNul);
        assert_eq!(IdError::ContainsNul.to_string(), NO_NUL_MESSAGE);
        assert!(!has_no_nul_byte("a\0b"));
        assert!(has_no_nul_byte("abc"));
        let id = Id::new("space_1").unwrap();
        assert_eq!(wire(&id), "\"space_1\"");
        assert_eq!(serde_json::from_str::<Id>("\"space_1\"").unwrap(), id);
        assert!(serde_json::from_str::<Id>("\"\"").is_err());
        assert!(serde_json::from_str::<Id>("\"a\\u0000b\"").is_err());
        assert!(id.validate().is_ok());
    }

    #[test]
    fn iso_date_requires_offset_and_round_trips() {
        for good in [
            "2026-01-01T00:00:00Z",
            "2026-01-01T12:30:45.123+05:30",
            "2026-01-01T12:30:45-08:00",
        ] {
            let date = IsoDate::new(good).unwrap();
            assert_eq!(date.as_str(), good);
            assert_eq!(wire(&date), serde_json::to_string(good).unwrap());
            assert_eq!(
                serde_json::from_str::<IsoDate>(&serde_json::to_string(good).unwrap()).unwrap(),
                date
            );
            assert!(date.validate().is_ok());
        }
        for bad in ["2026-01-01", "2026-01-01T12:30:45", "not-a-date", ""] {
            assert!(IsoDate::new(bad).is_err(), "should reject {bad:?}");
            assert!(
                serde_json::from_str::<IsoDate>(&serde_json::to_string(bad).unwrap()).is_err(),
                "serde should reject {bad:?}"
            );
        }
    }

    #[test]
    fn sandbox_kind_only_requires_non_empty() {
        assert_eq!(SandboxKind::new("").unwrap_err(), IdError::Empty);
        let kind = SandboxKind::new("docker").unwrap();
        assert_eq!(wire(&kind), "\"docker\"");
        assert_eq!(
            serde_json::from_str::<SandboxKind>("\"docker\"").unwrap(),
            kind
        );
    }

    #[test]
    fn actor_round_trips_camel_case_and_validates_email() {
        let actor = Actor {
            user_id: Id::new("user_1").unwrap(),
            space_id: Id::new("space_1").unwrap(),
            email: "a@example.com".to_owned(),
            is_deployment_owner: false,
        };
        let json = wire(&actor);
        assert!(json.contains("\"userId\":\"user_1\""), "{json}");
        assert!(json.contains("\"spaceId\":\"space_1\""), "{json}");
        assert!(json.contains("\"isDeploymentOwner\":false"), "{json}");
        let back: Actor = serde_json::from_str(&json).unwrap();
        assert_eq!(back, actor);
        assert!(actor.validate().is_ok());

        let mut bad = actor.clone();
        bad.email = "not-an-email".to_owned();
        assert!(bad.validate().is_err());
        bad.email = "a@b@example.com".to_owned();
        assert!(bad.validate().is_err());
    }
}
