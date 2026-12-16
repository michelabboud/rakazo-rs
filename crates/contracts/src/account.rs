//! TS source: packages/contracts/src/account/preferences.ts, me.ts, space-availability.ts,
//! ai-consent.ts, onboarding-checklist.ts, signup-attribution.ts, signup-survey.ts,
//! security-events.ts, audit-events.ts, auth.ts, analytics.ts, account-export.ts, account-rpc.ts.
//! Cross-domain nested values owned by sibling modules (bots/threads/runs/labs/nav-links/
//! bot-access) are carried as `serde_json::Value` where the full schema is not in this
//! assignment; field names and shapes at this boundary are preserved.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{Id, IsoDate};
use crate::spaces::SettingsScope;

/// Distinguishes an explicit JSON `null` (clear) from an omitted field for
/// `Option<Option<T>>` fields: absent uses the serde default (`None`),
/// present `null` becomes `Some(None)`, present value `Some(Some(v))`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

fn default_true() -> bool {
    true
}
fn default_limit() -> i64 {
    100
}

/// Where an account-owned item is available.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceAvailability {
    pub all_spaces: bool,
    pub space_ids: Vec<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPreferences {
    #[serde(default)]
    pub composer_model_picker: Option<bool>,
    #[serde(default)]
    pub stream_replies: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPreferencesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_model_picker: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_replies: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountChatPreferences {
    #[serde(flatten)]
    pub chat: ChatPreferences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_sounds: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountChatPreferencesPatch {
    #[serde(flatten)]
    pub chat: ChatPreferencesPatch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_sounds: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AvatarStyle {
    Robot,
    Organic,
}

/// True for an IANA timezone this runtime can format in (approximate port:
/// rejects offsets, accepts `UTC` and `Area/Location` names up to 64 chars).
pub fn is_valid_time_zone(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 || value.starts_with(['+', '-']) {
        return false;
    }
    if value == "UTC" {
        return true;
    }
    let mut parts = value.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(area), Some(city), None)
            if !area.is_empty()
                && !city.is_empty()
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
    )
}

/// TS `LAB_FEATURES` (contracts labs.ts), fixed rail order.
pub const LAB_FEATURES: [&str; 5] = ["mail", "calendar", "board", "collections", "brief_updates"];

/// TS `resolveLabs`: the stored features this release still knows,
/// plus the features the deployment turns on for everyone, in
/// `LAB_FEATURES` order.
pub fn resolve_labs(stored: &[String], deployment: &[String]) -> Vec<String> {
    LAB_FEATURES
        .iter()
        .filter(|feature| {
            deployment.iter().any(|d| d == *feature) || stored.iter().any(|s| s == *feature)
        })
        .map(|f| (*f).to_owned())
        .collect()
}

/// TS `toggleStoredLab`: filter the feature out, re-append it at
/// the end when enabled; other stored names (even unknown ones) stay.
pub fn toggle_stored_lab(stored: &[String], feature: &str, enabled: bool) -> Vec<String> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppLocale {
    #[serde(rename = "en")]
    En,
    #[serde(rename = "de")]
    De,
    #[serde(rename = "ko")]
    Ko,
    #[serde(rename = "tr")]
    Tr,
    #[serde(rename = "hi")]
    Hi,
    #[serde(rename = "pt-BR")]
    PtBr,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "zh-TW")]
    ZhTw,
    #[serde(rename = "es")]
    Es,
    #[serde(rename = "ru")]
    Ru,
    #[serde(rename = "fr")]
    Fr,
    #[serde(rename = "ar")]
    Ar,
    #[serde(rename = "he")]
    He,
    #[serde(rename = "id")]
    IdLocale,
    #[serde(rename = "it")]
    It,
    #[serde(rename = "nl")]
    Nl,
    #[serde(rename = "ja")]
    Ja,
    #[serde(rename = "pl")]
    Pl,
    #[serde(rename = "th")]
    Th,
    #[serde(rename = "uk")]
    Uk,
    #[serde(rename = "vi")]
    Vi,
}

pub const APP_LOCALES: [&str; 21] = [
    "en", "de", "ko", "tr", "hi", "pt-BR", "zh-CN", "zh-TW", "es", "ru", "fr", "ar", "he", "id",
    "it", "nl", "ja", "pl", "th", "uk", "vi",
];

pub const AI_DISCLOSURE_VERSION: &str = "2026-11-12";
pub const AI_CONSENT_REQUIRED: &str =
    "Review AI data sharing in Account settings before continuing.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiDataUse {
    Model,
    Voice,
    Memory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceOperation {
    Synthesize,
    Transcribe,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConsentQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uses: Option<Vec<AiDataUse>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_operation: Option<VoiceOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiRecipient {
    pub key: String,
    pub name: String,
    #[serde(rename = "use")]
    pub data_use: AiDataUse,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_url: Option<String>,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optional: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declined: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConsentStatus {
    pub scope: String,
    pub version: String,
    pub recipients: Vec<AiRecipient>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingChecklistStepId {
    FirstMessage,
    ConnectApp,
    CreateRoutine,
    SecondBot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingChecklistStep {
    pub id: OnboardingChecklistStepId,
    pub completed: bool,
    pub reward_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingChecklist {
    pub eligible: bool,
    pub credits_enabled: bool,
    pub total_reward_cents: i64,
    pub earned_reward_cents: i64,
    pub steps: Vec<OnboardingChecklistStep>,
}

pub const SIGNUP_ATTRIBUTION_COOKIE: &str = "rakazo_signup_attribution";
pub const SIGNUP_SURFACE_HEADER: &str = "x-rakazo-signup-surface";
pub const ANALYTICS_VISITOR_COOKIE: &str = "rakazo_analytics_visitor";

/// Opaque anonymous visitor id from the marketing site.
pub type AnalyticsVisitorId = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignupSurface {
    Web,
    Desktop,
    Ios,
    Android,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignupAttribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<SignupSurface>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utm_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utm_medium: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utm_campaign: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utm_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utm_term: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referring_domain: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignupSurveyUse {
    Personal,
    Work,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignupSurveyTeamSize {
    #[serde(rename = "1")]
    One,
    #[serde(rename = "2-10")]
    TwoTo10,
    #[serde(rename = "11-50")]
    ElevenTo50,
    #[serde(rename = "51-200")]
    FiftyOneTo200,
    #[serde(rename = "201+")]
    TwoHundredOnePlus,
}

pub const SIGNUP_SURVEY_TEAM_SIZES: [&str; 5] = ["1", "2-10", "11-50", "51-200", "201+"];
pub const SIGNUP_SURVEY_REASON_MAX: usize = 2000;
pub const SIGNUP_SURVEY_SOURCE_MAX: usize = 500;

pub fn signup_survey_asks_team_size(use_: Option<SignupSurveyUse>) -> bool {
    matches!(use_, Some(SignupSurveyUse::Work | SignupSurveyUse::Both))
}

pub const SIGNUP_WALKTHROUGH_STEPS: [&str; 7] = [
    "team",
    "routines",
    "models",
    "use",
    "team-size",
    "source",
    "reason",
];

/// Ordered walkthrough steps; omits team-size unless work/both is chosen.
pub fn signup_walkthrough_steps(use_: Option<SignupSurveyUse>) -> Vec<SignupWalkthroughStep> {
    SIGNUP_WALKTHROUGH_STEPS
        .iter()
        .filter(|s| **s != "team-size" || signup_survey_asks_team_size(use_))
        .map(|s| match *s {
            "team" => SignupWalkthroughStep::Team,
            "routines" => SignupWalkthroughStep::Routines,
            "models" => SignupWalkthroughStep::Models,
            "use" => SignupWalkthroughStep::Use,
            "team-size" => SignupWalkthroughStep::TeamSize,
            "source" => SignupWalkthroughStep::Source,
            _ => SignupWalkthroughStep::Reason,
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignupWalkthroughStep {
    Team,
    Routines,
    Models,
    Use,
    TeamSize,
    Source,
    Reason,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignupSurvey {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(rename = "use", default, skip_serializing_if = "Option::is_none")]
    pub use_: Option<SignupSurveyUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_size: Option<SignupSurveyTeamSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecurityEventType {
    #[serde(rename = "auth.sign_up")]
    AuthSignUp,
    #[serde(rename = "auth.sign_up.failed")]
    AuthSignUpFailed,
    #[serde(rename = "auth.sign_in")]
    AuthSignIn,
    #[serde(rename = "auth.sign_in.failed")]
    AuthSignInFailed,
    #[serde(rename = "auth.sign_out")]
    AuthSignOut,
    #[serde(rename = "auth.session.revoked")]
    AuthSessionRevoked,
    #[serde(rename = "auth.password.changed")]
    AuthPasswordChanged,
    #[serde(rename = "auth.passkey.added")]
    AuthPasskeyAdded,
    #[serde(rename = "auth.passkey.changed")]
    AuthPasskeyChanged,
    #[serde(rename = "auth.passkey.removed")]
    AuthPasskeyRemoved,
    #[serde(rename = "auth.account.delete_requested")]
    AuthAccountDeleteRequested,
    #[serde(rename = "auth.account.deleted")]
    AuthAccountDeleted,
    #[serde(rename = "auth.account.deactivated")]
    AuthAccountDeactivated,
    #[serde(rename = "auth.account.reactivated")]
    AuthAccountReactivated,
    #[serde(rename = "auth.identity.confirmed")]
    AuthIdentityConfirmed,
    #[serde(rename = "credential.created")]
    CredentialCreated,
    #[serde(rename = "credential.changed")]
    CredentialChanged,
    #[serde(rename = "credential.deleted")]
    CredentialDeleted,
    #[serde(rename = "credential.revealed")]
    CredentialRevealed,
    #[serde(rename = "device.paired")]
    DevicePaired,
    #[serde(rename = "device.tied")]
    DeviceTied,
    #[serde(rename = "device.revoked")]
    DeviceRevoked,
    #[serde(rename = "device.granted")]
    DeviceGranted,
    #[serde(rename = "device.grant_revoked")]
    DeviceGrantRevoked,
    #[serde(rename = "deployment.settings.changed")]
    DeploymentSettingsChanged,
    #[serde(rename = "approval.decided")]
    ApprovalDecided,
    #[serde(rename = "approval.policy.changed")]
    ApprovalPolicyChanged,
    #[serde(rename = "bot_email.policy.changed")]
    BotEmailPolicyChanged,
    #[serde(rename = "space.invite.created")]
    SpaceInviteCreated,
    #[serde(rename = "space.invites.cancelled")]
    SpaceInvitesCancelled,
    #[serde(rename = "space.member.joined")]
    SpaceMemberJoined,
    #[serde(rename = "space.member.removed")]
    SpaceMemberRemoved,
    #[serde(rename = "space.member.left")]
    SpaceMemberLeft,
    #[serde(rename = "organization.invitation.sent")]
    OrganizationInvitationSent,
    #[serde(rename = "egress.refused")]
    EgressRefused,
    #[serde(rename = "rate_limit.hit")]
    RateLimitHit,
}

/// Small, flat, content-free metadata: string/number/bool/null values.
pub type SecurityEventMetadata = BTreeMap<String, Value>;
pub type AuditEventMetadata = SecurityEventMetadata;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub event_type: SecurityEventType,
    pub user_id: Option<String>,
    pub space_id: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub metadata: SecurityEventMetadata,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityEventListInput {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<SecurityEventType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditActorType {
    User,
    Bot,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Success,
    Failure,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEvent {
    pub id: String,
    pub created_at: String,
    pub organization_id: String,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    pub actor_type: AuditActorType,
    pub actor_id: Option<String>,
    pub actor_label: Option<String>,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub target_label: Option<String>,
    pub outcome: AuditOutcome,
    pub run_id: Option<String>,
    pub thread_id: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub metadata: AuditEventMetadata,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEventFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEventListInput {
    #[serde(flatten)]
    pub filter: AuditEventFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEventPage {
    pub events: Vec<AuditEvent>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInProviderVariant {
    Solid,
    Outline,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignInProviderPath {
    pub d: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInProviderMark {
    pub view_box: String,
    pub paths: Vec<SignInProviderPath>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInProviderPresentation {
    pub variant: SignInProviderVariant,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<SignInProviderMark>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInProvider {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<SignInProviderPresentation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SsoAvailability {
    Available,
    Unavailable,
    Checking,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoInfo {
    pub name: String,
    pub availability: SsoAvailability,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SsoName {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativePasskeys {
    pub ios: bool,
    pub android: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DemoAccount {
    pub email: String,
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCapabilities {
    pub sso: Option<SsoInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<SignInProvider>>,
    pub password_auth: bool,
    pub password_reset: bool,
    pub reset_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_code: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_open: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_account_setup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub passkey_rp_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_passkeys: Option<NativePasskeys>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub passkey_sign_in_url: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub crisp_website_id: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub demo_account: Option<Option<DemoAccount>>,
}

pub const EXACT_SIGN_IN_CALLBACK_URL: &str = "rakazo-exact://sign-in";
pub const DESKTOP_SSO_RETURN_URL: &str = "rakazo://sso";
pub const LAST_SIGN_IN_COOKIE: &str = "rakazo_last_sign_in";
pub const MAX_SIGNED_IN_ACCOUNTS: usize = 10;
pub const IDENTITY_CONFIRMATION_REQUIRED: &str = "IDENTITY_CONFIRMATION_REQUIRED";

/// The chooser button a remembered sign-in method belongs to.
pub fn last_sign_in_choice(method: Option<&str>) -> Option<&str> {
    match method {
        None | Some("") => None,
        Some("email" | "email-otp") => Some("email"),
        Some(other) => Some(other),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSecurity {
    pub has_password: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_change_enabled: Option<bool>,
    pub fresh_oidc_auth: bool,
    pub sso_linked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_provider_ids: Option<Vec<String>>,
    pub email_deletion: bool,
    pub sso: Option<SsoName>,
}

pub fn legacy_account_security() -> AccountSecurity {
    AccountSecurity {
        has_password: true,
        password_change_enabled: Some(true),
        fresh_oidc_auth: false,
        sso_linked: false,
        linked_provider_ids: None,
        email_deletion: false,
        sso: None,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwitchableAccount {
    pub id: String,
    pub name: String,
    pub email: String,
    pub image: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerHost {
    Docker,
    #[serde(rename = "this-mac")]
    ThisMac,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentWalletProvider {
    pub id: String,
    pub name: String,
}

/// me.ts MeSchema. `labs`/`navLinks` mirror labs.ts / clients/nav-links.ts;
/// `botAvatarSet` mirrors bots/bot-avatar.ts BotAvatarSetSchema (string here).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meetings_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_upload_size_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attachments_per_message: Option<i64>,
    #[serde(default)]
    pub labs: Vec<String>,
    #[serde(default)]
    pub labs_available: Vec<String>,
    pub ticket_board_enabled: bool,
    #[serde(default)]
    pub phone_calls_enabled: bool,
    #[serde(default)]
    pub nav_links: Vec<Value>,
    pub user_id: Id,
    pub email: String,
    pub name: String,
    pub space_id: Id,
    pub is_deployment_owner: bool,
    #[serde(default)]
    pub is_admin: bool,
    pub needs_model: bool,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_credential_id: Option<Option<String>>,
    pub host_credential_provider: Option<String>,
    pub host_credential_source: Option<String>,
    pub computer_host: Option<ComputerHost>,
    pub can_choose_host_computer: bool,
    pub sandbox_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_settings_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_sharing_enabled: Option<bool>,
    #[serde(default)]
    pub mcp_stdio_enabled: bool,
    pub avatar_style: AvatarStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_avatar_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_preferences: Option<AccountChatPreferences>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub timezone: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub locale: Option<Option<String>>,
    pub billing_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_signup_survey: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signup_survey_before_payment: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_walkthrough: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub payment_wallet_provider: Option<Option<PaymentWalletProvider>>,
}

/// me.ts AppBootstrapSchema; bots/groups/sections/thread mirror sibling schemas as Value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppBootstrap {
    pub me: Me,
    pub bots: Vec<Value>,
    pub groups: Vec<Value>,
    pub bot_sections: Vec<Value>,
    pub archived_bots: Vec<Value>,
    pub archived_groups: Vec<Value>,
    pub thread: Option<Value>,
    pub routines: Vec<crate::routines::Routine>,
    pub spaces: Vec<crate::spaces::Space>,
    #[serde(default = "default_true")]
    pub first_bot_due: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_space_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_space_id: Option<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsScreen {
    Home,
    Chat,
    Onboarding,
    Settings,
    Integrations,
    Artifacts,
    Board,
    Computer,
    Search,
    BotProfile,
    Routine,
    NewBot,
    Plans,
}

pub type AnalyticsSurface = SignupSurface;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsScreenInput {
    pub screen: AnalyticsScreen,
    pub surface: AnalyticsSurface,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsBotSetting {
    Name,
    Description,
    Instructions,
    Avatar,
    Notifications,
    Memory,
    Voice,
    AutoSpeak,
    Model,
    Thinking,
    Computer,
    TeamChat,
    CrossSpace,
    DailyCheckIns,
    FleetManagement,
    ReplyMode,
    Tools,
}

/// RUN_ERROR_KINDS plus "other"; wire strings match runs.ts.
pub type AnalyticsErrorKind = String;
/// RunTriggerSchema wire value (runs.ts, sibling-owned enum).
pub type AnalyticsTrigger = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsModelConnectMethod {
    ApiKey,
    Oauth,
    Credits,
    Compatible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsModelSignInFlow {
    DeviceCode,
    PasteCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsModelSignInStep {
    PageOpened,
    CodeCopied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsModelSignInEndReason {
    Expired,
    Cancelled,
    Replaced,
    Left,
    ProviderRefused,
    TimedOut,
    SaveFailed,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsModelSignInErrorClass {
    Denied,
    InvalidCode,
    Rejected,
    RateLimited,
    Unavailable,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsModelSignInStepInput {
    #[serde(rename = "loginId")]
    pub login_id: String,
    pub step: AnalyticsModelSignInStep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsPlan {
    OwnKey,
    Credits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsTrialOutcome {
    Paid,
    PaymentFailed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleEmailKind {
    #[serde(rename = "model-credit")]
    ModelCredit,
    #[serde(rename = "agent-import")]
    AgentImport,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsPersonProperties {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_customer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signup_survey_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signup_survey_source: Option<String>,
}

/// Shared plan-terms fields of billing analytics events (flattened in variants).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsPlanTerms {
    pub plan: AnalyticsPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub interval: String,
    pub amount_cents: i64,
}

impl AnalyticsPlanTerms {
    pub fn new(plan: AnalyticsPlan, interval: String, amount_cents: i64) -> Self {
        Self {
            plan,
            tier: None,
            interval,
            amount_cents,
        }
    }
}

/// analytics.ts AnalyticsEvent discriminated union on `name`.
/// `trigger` mirrors runs.ts RunTriggerSchema; `errorKind` is a run error kind or "other".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "name",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AnalyticsEvent {
    AccountCreated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<SignupSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utm_source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utm_medium: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utm_campaign: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utm_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utm_term: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        referring_domain: Option<String>,
    },
    SignedIn {},
    ScreenViewed {
        screen: AnalyticsScreen,
        surface: AnalyticsSurface,
    },
    MessageSent {
        trigger: AnalyticsTrigger,
    },
    RunStarted {
        trigger: AnalyticsTrigger,
    },
    RunCompleted {
        trigger: AnalyticsTrigger,
    },
    RunFailed {
        trigger: AnalyticsTrigger,
        #[serde(rename = "errorKind")]
        error_kind: AnalyticsErrorKind,
    },
    ModelConnectStarted {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "appVersion")]
        app_version: Option<String>,
    },
    ModelConnected {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<AnalyticsModelSignInFlow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "durationMs")]
        duration_ms: Option<i64>,
    },
    ModelConnectCodeIssued {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        flow: AnalyticsModelSignInFlow,
    },
    ModelConnectPageOpened {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        flow: AnalyticsModelSignInFlow,
    },
    ModelConnectCodeCopied {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        flow: AnalyticsModelSignInFlow,
    },
    ModelConnectEnded {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        flow: AnalyticsModelSignInFlow,
        reason: AnalyticsModelSignInEndReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "errorClass")]
        error_class: Option<AnalyticsModelSignInErrorClass>,
        #[serde(rename = "durationMs")]
        duration_ms: i64,
    },
    ModelConnectFailed {
        method: AnalyticsModelConnectMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<AnalyticsSurface>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<i64>,
        #[serde(rename = "errorKind")]
        error_kind: AnalyticsErrorKind,
    },
    ToolConnected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<String>,
    },
    BotSettingChanged {
        setting: AnalyticsBotSetting,
    },
    ComputerRepairStarted {
        action: ComputerRepairAction,
    },
    SignupSurveyAnswered {
        skipped: bool,
        #[serde(rename = "use", default, skip_serializing_if = "Option::is_none")]
        use_: Option<SignupSurveyUse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "teamSize")]
        team_size: Option<SignupSurveyTeamSize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "surveySource")]
        survey_source: Option<String>,
    },
    CheckoutOpened {
        #[serde(flatten)]
        terms: AnalyticsPlanTerms,
    },
    SubscriptionStarted {
        #[serde(flatten)]
        terms: AnalyticsPlanTerms,
        #[serde(rename = "billingCustomerId")]
        billing_customer_id: String,
        trial: bool,
    },
    SubscriptionFirstPaid {
        #[serde(flatten)]
        terms: AnalyticsPlanTerms,
        #[serde(rename = "billingCustomerId")]
        billing_customer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "paymentDateEstimated")]
        payment_date_estimated: Option<bool>,
    },
    TrialEnded {
        #[serde(flatten)]
        terms: AnalyticsPlanTerms,
        #[serde(rename = "billingCustomerId")]
        billing_customer_id: String,
        converted: bool,
        outcome: AnalyticsTrialOutcome,
    },
    PaymentRecovered {
        #[serde(flatten)]
        terms: AnalyticsPlanTerms,
        #[serde(rename = "billingCustomerId")]
        billing_customer_id: String,
    },
    LifecycleEmailSent {
        email: LifecycleEmailKind,
    },
    ModelCreditGranted {},
    ModelCreditGrantSpent {},
    OnboardingOpenerAnswered {
        opener: OnboardingOpener,
        method: OnboardingOpenerMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "optionId")]
        option_id: Option<String>,
    },
    OnboardingChecklistRewardGranted {
        step: OnboardingChecklistStepId,
        #[serde(rename = "rewardCents")]
        reward_cents: i64,
    },
    SubscriptionCancelFeedback {
        #[serde(rename = "billingCustomerId")]
        billing_customer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        commented: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerRepairAction {
    Reset,
    Recover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingOpener {
    IntroAsk,
    FocusChoice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingOpenerMethod {
    Option,
    Freeform,
    Dismissed,
}

pub const ACCOUNT_EXPORT_FORMAT: &str = "rakazo-account-export";
pub const ACCOUNT_EXPORT_VERSION: i64 = 1;
pub const ACCOUNT_EXPORT_MANIFEST_PATH: &str = "manifest.json";
pub const ACCOUNT_EXPORT_PAGE_PATH: &str = "/account-data/export";
pub const ACCOUNT_IMPORT_PAGE_PATH: &str = "/account-data/import";

pub fn account_export_records_path(space_id: &str) -> String {
    format!("spaces/{space_id}/records.jsonl")
}
pub fn account_export_artifact_path(space_id: &str, artifact_id: &str) -> String {
    format!("spaces/{space_id}/artifacts/{artifact_id}")
}
pub fn account_export_home_file_path(space_id: &str, bot_id: &str, path: &str) -> String {
    format!("spaces/{space_id}/homes/{bot_id}/{path}")
}
pub fn account_export_executables_path(space_id: &str) -> String {
    format!("spaces/{space_id}/executables.json")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportUser {
    pub name: String,
    pub email: String,
    pub timezone: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportSpace {
    pub id: Id,
    pub name: String,
    pub created_at: IsoDate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportManifest {
    pub format: String,
    pub version: i64,
    pub exported_at: IsoDate,
    pub user: AccountExportUser,
    pub spaces: Vec<AccountExportSpace>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportExecutable {
    pub bot_id: Id,
    pub path: String,
}
pub type AccountExportExecutables = Vec<AccountExportExecutable>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountImportSpace {
    pub id: Id,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountImportResult {
    pub spaces: Vec<AccountImportSpace>,
}

/// ExportManifestSchema (account-export.ts); history mirrors ThreadMessageSchema as Value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportManifestBot {
    pub name: String,
    pub description: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportManifestMemoryFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportManifestRoutine {
    pub name: String,
    pub prompt: String,
    pub crons: Vec<String>,
    pub timezone: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportManifestFile {
    pub path: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportManifest {
    pub version: i64,
    pub exported_at: String,
    pub bot: ExportManifestBot,
    pub memory: Vec<ExportManifestMemoryFile>,
    pub routines: Vec<ExportManifestRoutine>,
    pub files: Vec<ExportManifestFile>,
    pub history: Vec<Value>,
}

/// AccountExportRecordSchema discriminated union on `type`.
/// `blocks`/`watch`/`files`/`replyQuotes` stay JSON values (z.json() in TS).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AccountExportRecord {
    BotSection {
        id: Id,
        name: String,
        position: i64,
        created_at: IsoDate,
    },
    Bot {
        id: Id,
        name: String,
        description: String,
        instructions: String,
        color: String,
        avatar_set: String,
        notify_on_finish: bool,
        pinned: bool,
        position: i64,
        section_id: Option<Id>,
        archived_at: Option<IsoDate>,
        parent_bot_id: Option<Id>,
        memory_scope: Option<String>,
        voice_id: Option<String>,
        auto_speak: bool,
        model_provider: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<String>,
        disabled_builtin_tools: Vec<String>,
        team_chat_ambient_enabled: bool,
        team_chat_rules: String,
        cross_space_communication: bool,
        #[serde(default = "default_true")]
        daily_check_ins: bool,
        fleet_management: bool,
        #[serde(default)]
        reply_mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_mode: Option<String>,
        created_at: IsoDate,
    },
    ChatGroup {
        id: Id,
        name: String,
        pinned: bool,
        section_id: Option<Id>,
        archived_at: Option<IsoDate>,
        #[serde(rename = "botIds")]
        bot_ids: Vec<Id>,
        created_at: IsoDate,
    },
    Thread {
        id: Id,
        bot_id: Option<Id>,
        group_id: Option<Id>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        helper_bot_id: Option<Option<Id>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member_bot_id: Option<Id>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member_bot_name: Option<String>,
        history_compacted_up_to_seq: Option<i64>,
        history_compaction_summary: Option<String>,
        created_at: IsoDate,
    },
    Message {
        id: Id,
        thread_id: Id,
        seq: i64,
        role: String,
        blocks: Value,
        bot_id: Option<Id>,
        reply_to_message_id: Option<Id>,
        reply_quote: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_at: Option<IsoDate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_quotes: Option<Value>,
        created_at: IsoDate,
    },
    Page {
        id: Id,
        bot_id: Option<Id>,
        group_id: Option<Id>,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon_color: Option<Option<String>>,
        pinned_at: Option<IsoDate>,
        current_version: i64,
        created_at: IsoDate,
        updated_at: IsoDate,
    },
    PageVersion {
        id: Id,
        page_id: Id,
        version: i64,
        title: String,
        source: String,
        created_at: IsoDate,
    },
    Artifact {
        id: Id,
        bot_id: Option<Id>,
        group_id: Option<Id>,
        name: String,
        description: Option<String>,
        mime_type: String,
        size: i64,
        hash: String,
        root_artifact_id: Option<Id>,
        version: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standalone: Option<bool>,
        created_at: IsoDate,
    },
    MemoryDocument {
        id: Id,
        bot_id: Option<Id>,
        scope: String,
        path: String,
        content: String,
        revision: i64,
        created_at: IsoDate,
        updated_at: IsoDate,
    },
    MemoryRevision {
        id: Id,
        document_id: Id,
        revision: i64,
        content: String,
        source_thread_id: Option<Id>,
        created_at: IsoDate,
    },
    MemberMemoryDocument {
        id: Id,
        bot_id: Id,
        bot_name: String,
        path: String,
        content: String,
        revision: i64,
        created_at: IsoDate,
        updated_at: IsoDate,
    },
    MemberMemoryRevision {
        id: Id,
        document_id: Id,
        revision: i64,
        content: String,
        source_thread_id: Option<Id>,
        created_at: IsoDate,
    },
    Routine {
        id: Id,
        bot_id: Id,
        thread_id: Option<Id>,
        name: String,
        prompt: String,
        crons: Vec<String>,
        timezone: String,
        active: bool,
        notify: bool,
        #[serde(default)]
        in_chat: bool,
        message_provider: Option<String>,
        #[serde(default)]
        event_filters: Value,
        model_provider: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<String>,
        watch: Option<Value>,
        #[serde(default)]
        ends_at: Option<IsoDate>,
        created_at: IsoDate,
    },
    ScratchpadItem {
        id: Id,
        bot_id: Id,
        title: String,
        status: String,
        notes: String,
        created_at: IsoDate,
        updated_at: IsoDate,
    },
    AgentSkill {
        id: Id,
        name: String,
        description: String,
        content: String,
        files: Option<Value>,
        created_at: IsoDate,
    },
    Board {
        id: Id,
        name: String,
        ticket_prefix: String,
    },
    Ticket {
        id: Id,
        number: i64,
        title: String,
        description: Option<String>,
        status: String,
        priority: Option<String>,
        assignee_bot_id: Option<Id>,
        created_by_bot_id: Option<Id>,
        created_by_exporter: bool,
        created_at: IsoDate,
        updated_at: IsoDate,
        completed_at: Option<IsoDate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archived_at: Option<Option<IsoDate>>,
    },
    TicketComment {
        id: Id,
        ticket_id: Id,
        author_bot_id: Option<Id>,
        authored_by_exporter: bool,
        body: String,
        created_at: IsoDate,
    },
}

/// account-rpc.ts inputs/outputs not already covered by the domain structs above.
/// ApiKey shapes mirror bot-access/bot-access.ts (sibling-owned) as Value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseFreshness {
    pub latest_release: String,
    pub days_behind: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpConsentInput {
    pub accept: bool,
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConsentOutput {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpClientSummary {
    pub id: Id,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApiKeyCreateInput {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlOutput {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConsentAllowInput {
    pub scope: String,
    pub version: String,
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConsentDeclineInput {
    pub scope: String,
    pub version: String,
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiConsentRevokeInput {
    pub key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HealthOutput {
    pub ok: bool,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabToggle {
    pub feature: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferencesUpdateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_style: Option<AvatarStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_avatar_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_preferences: Option<AccountChatPreferencesPatch>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub timezone: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<AppLocale>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lab_toggle: Option<LabToggle>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdoptTimezoneInput {
    pub timezone: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FirstBotOutput {
    #[serde(rename = "botId")]
    pub bot_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingStartOutput {
    pub ok: bool,
    pub first_bot: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotIdOnlyInput {
    pub bot_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingChooseInput {
    pub bot_id: Id,
    pub option_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConnectedInput {
    pub bot_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_connection_id: Option<Id>,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportAccountPageOutput {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountTokenOutput {
    pub token: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn me_preferences_and_survey_round_trip() {
        let json = r#"{"userId":"u1","email":"a@x.com","name":"A","spaceId":"s1","isDeploymentOwner":false,"needsModel":false,"defaultProvider":null,"defaultModel":null,"hostCredentialProvider":null,"hostCredentialSource":null,"computerHost":null,"canChooseHostComputer":false,"sandboxProvider":"docker","avatarStyle":"robot","billingEnabled":true,"ticketBoardEnabled":false}"#;
        let me: Me = serde_json::from_str(json).unwrap();
        let wire = round_trip(me);
        assert!(wire.contains(r#""avatarStyle":"robot""#), "{wire}");
        assert!(wire.contains(r#""labs":[]"#), "{wire}");
        let prefs: ChatPreferences =
            serde_json::from_str(r#"{"composerModelPicker":null,"streamReplies":true}"#).unwrap();
        round_trip(prefs);
        let survey: SignupSurvey =
            serde_json::from_str(r#"{"use":"work","teamSize":"2-10"}"#).unwrap();
        let wire = round_trip(survey);
        assert!(wire.contains(r#""teamSize":"2-10""#), "{wire}");
        assert!(signup_survey_asks_team_size(Some(SignupSurveyUse::Work)));
        assert!(is_valid_time_zone("Pacific/Auckland"));
        assert!(!is_valid_time_zone("+05:00"));
    }

    #[test]
    fn security_audit_auth_and_analytics_round_trip() {
        let ev: SecurityEvent = serde_json::from_str(
            r#"{"id":"e1","type":"auth.sign_in","userId":"u1","spaceId":null,"ip":null,"userAgent":null,"metadata":{"ok":true},"createdAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        round_trip(ev);
        let caps: AuthCapabilities = serde_json::from_str(
            r#"{"sso":null,"passwordAuth":true,"passwordReset":false,"resetUrl":null}"#,
        )
        .unwrap();
        round_trip(caps);
        let event: AnalyticsEvent =
            serde_json::from_str(r#"{"name":"screen_viewed","screen":"chat","surface":"web"}"#)
                .unwrap();
        let wire = round_trip(event);
        assert!(wire.contains(r#""name":"screen_viewed""#), "{wire}");
        let page: AuditEventPage =
            serde_json::from_str(r#"{"events":[],"nextCursor":null}"#).unwrap();
        round_trip(page);
        assert_eq!(last_sign_in_choice(Some("email-otp")), Some("email"));
    }

    #[test]
    fn export_schemas_round_trip() {
        let manifest: AccountExportManifest = serde_json::from_str(
            r#"{"format":"rakazo-account-export","version":1,"exportedAt":"2026-01-01T00:00:00Z","user":{"name":"A","email":"a@x.com","timezone":null},"spaces":[{"id":"s1","name":"Work","createdAt":"2026-01-01T00:00:00Z"}]}"#,
        )
        .unwrap();
        round_trip(manifest);
        let record: AccountExportRecord = serde_json::from_str(
            r#"{"type":"board","id":"b1","name":"Board","ticketPrefix":"RK"}"#,
        )
        .unwrap();
        let wire = round_trip(record);
        assert!(wire.contains(r#""ticketPrefix":"RK""#), "{wire}");
        assert_eq!(account_export_records_path("s1"), "spaces/s1/records.jsonl");
    }
}
