//! TS source: ~/projects/rakazo/packages/contracts/src/threads/message-blocks.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/threads/chart-limits.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! Fields whose TS type lives in another domain (integrations/phone-calls) are
//! `serde_json::Value` placeholders until those children land; see unresolved.

use crate::bots::ThinkingLevel;
use crate::bots_secrets::{BotSecretDestination, OneTimeCodeTarget};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// TS `MAX_CHART_DATA_ROWS` (chart-limits.ts).
pub const MAX_CHART_DATA_ROWS: usize = 5_000;

/// TS `MessageRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Bot,
    System,
}

/// TS `BotMessageIntent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotMessageIntent {
    Request,
    Result,
    Question,
    Status,
    Fyi,
}

/// What a routine row in the chat says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineEventChange {
    Created,
    Updated,
    Enabled,
    Disabled,
    Deleted,
    Ended,
}

/// An option added to a new user's first bot's opening question.
pub const AGENT_IMPORT_ASK_ACTION_ID: &str = "agent-import";

/// TS `SecretAskPurpose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretAskPurpose {
    Otp,
    Password,
    ApiKey,
}

/// The settings a bot can change on itself from chat. All fields nullable-optional
/// in TS; inner lengths are checked by [`validate_bot_settings_values`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub struct BotSettingsValues {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_speak: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<Option<String>>,
}


/// TS `BotSettingsValuesSchema` bounds on the inner strings.
pub fn validate_bot_settings_values(v: &BotSettingsValues) -> Result<(), ValidationError> {
    let check = |o: &Option<Option<String>>, min: usize, max: usize| match o {
        Some(Some(s)) => {
            let t = s.trim();
            if t.chars().count() >= min && t.chars().count() <= max {
                Ok(())
            } else {
                Err(ValidationError::new("bot_settings_value_length"))
            }
        }
        _ => Ok(()),
    };
    check(&v.model_provider, 1, 80)?;
    check(&v.model_id, 1, 200)?;
    check(&v.voice_id, 0, 120)
}

/// TS `AskReceipt` item line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AskReceiptItem {
    #[validate(length(max = 200))]
    pub name: String,
    #[validate(length(max = 100))]
    pub amount: String,
}

/// TS `AskReceipt.more`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AskReceiptMore {
    #[validate(range(min = 1))]
    pub count: i64,
    pub at_least: bool,
}

/// TS `amountSource` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskReceiptAmountSource {
    Button,
    Page,
}

/// A payment's order as read from the page: every value is page text, none checked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct AskReceipt {
    /// The pay button's label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub button: Option<String>,
    #[validate(length(max = 30))]
    pub items: Vec<AskReceiptItem>,
    /// Order lines the card leaves out; `atLeast` when the page may list even more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<AskReceiptMore>,
    /// What is paid: the amount the button names, or else the page's total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub amount: Option<String>,
    pub amount_source: AskReceiptAmountSource,
    /// The page's total beside a button that names its own amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub total: Option<String>,
}

/// Display-order routine approval fields (TS `RoutineApprovalField`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineApprovalField {
    Active,
    Name,
    Schedule,
    Timezone,
    NextRun,
    InChat,
    Prompt,
}

pub const ROUTINE_APPROVAL_FIELDS: [RoutineApprovalField; 7] = [
    RoutineApprovalField::Active,
    RoutineApprovalField::Name,
    RoutineApprovalField::Schedule,
    RoutineApprovalField::Timezone,
    RoutineApprovalField::NextRun,
    RoutineApprovalField::InChat,
    RoutineApprovalField::Prompt,
];

/// One field change in a proposed routine edit; values are string, boolean or null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineApprovalChange {
    pub field: RoutineApprovalField,
    pub before: serde_json::Value,
    pub after: serde_json::Value,
}

/// A proposed routine edit on an ask card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineUpdateApproval {
    pub changes: Vec<RoutineApprovalChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// TS `ProductItemSchema` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ProductItem {
    #[validate(length(min = 1, max = 200))]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 2048))]
    pub href: Option<String>,
    #[validate(length(min = 1, max = 5))]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 80))]
    pub price: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 80))]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 120))]
    pub store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0.0, max = 5.0))]
    pub rating: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub reviews: Option<i64>,
    /// False for a sold-out item, which can offer to watch for its restock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_stock: Option<bool>,
    /// The option shown, such as a size or color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 120))]
    pub variant: Option<String>,
}

pub const MAX_PRODUCTS: usize = 10;

/// TS `ProductsInputSchema` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ProductsInput {
    #[validate(length(min = 1, max = 10))]
    pub items: Vec<ProductItem>,
}

/// Rows embedded in a chart spec (`spec.data` plus each mark's `data`), TS helper.
pub fn embedded_chart_row_count(spec: &serde_json::Value) -> usize {
    let mut total = spec
        .get("data")
        .and_then(|d| d.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if let Some(marks) = spec.get("marks").and_then(|m| m.as_array()) {
        for mark in marks {
            total += mark
                .get("data")
                .and_then(|d| d.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
        }
    }
    total
}

/// TS `ChartBlock` row limit: `data` rows plus embedded spec rows <= 5000.
pub fn chart_block_within_row_limit(data_len: usize, spec: &serde_json::Value) -> bool {
    data_len + embedded_chart_row_count(spec) <= MAX_CHART_DATA_ROWS
}

/// `ask.instructionUpdate` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionUpdate {
    pub bot_id: String,
    pub before: String,
    pub after: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_version_id: Option<String>,
}

/// `ask.settingsUpdate` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsUpdate {
    pub bot_id: String,
    pub before: BotSettingsValues,
    pub after: BotSettingsValues,
}

/// `ask.replaces` payload (login card replaced login + site).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReplacedLogin {
    #[validate(length(max = 64))]
    pub id: String,
    #[validate(length(max = 2048))]
    pub origin: String,
}

/// `ask.actions[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskAction {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AskActionOutcome>,
}

/// `ask.actions[].outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskActionOutcome {
    Created,
    Cancelled,
}

/// `ask.input` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskInputKind {
    Text,
    Secret,
}

/// `ask.detailFormat` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskDetailFormat {
    Text,
    Code,
}

/// `ask.status` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskStatus {
    Pending,
    Answered,
}

/// `choice.options[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceOption {
    pub id: String,
    pub letter: String,
    pub label: String,
}

/// `card.lines[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardLine {
    pub k: String,
    pub v: String,
}

/// `steps.steps[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepEntry {
    pub label: String,
    pub count: i64,
    /// What the bot wrote just before this step, kept out of its reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How many of this step's calls succeeded, failed, or were stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<StepOutcomes>,
}

/// `steps.steps[].outcomes` (positive counts when present).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepOutcomes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<i64>,
}

/// `skill_draft.playbook`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPlaybook {
    pub when_to_use: String,
    pub inputs: Vec<String>,
    pub steps: Vec<String>,
    pub how_to_check: String,
    pub what_to_return: String,
    pub approval_boundaries: String,
    pub failure_handling: String,
}

/// TS `MessageBlock` discriminated union on `kind` (33 variants, TS order).
/// True-only literals in TS are `Option<bool>` here (presence carries the flag).
#[allow(clippy::large_enum_variant)] // Mirrors the TS union shape; variants stay unboxed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MessageBlock {
    Text {
        text: String,
        /// A peer turn's reply the person needs to see in their own chat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_inline: Option<bool>,
    },
    Card {
        lines: Vec<CardLine>,
    },
    Ask {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_effect_id: Option<String>,
        /// TS `OutgoingDraft` (integrations domain): opaque until that child lands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outgoing_draft: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instruction_update: Option<InstructionUpdate>,
        /// A settings change made from chat; undo writes `before` back while `after` holds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings_update: Option<SettingsUpdate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail_format: Option<AskDetailFormat>,
        /// A proposed routine edit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        routine_update: Option<RoutineUpdateApproval>,
        /// On a payment card, the order as the page shows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<AskReceipt>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<AskInputKind>,
        /// Why the secret is needed; drives field label on the masked card.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<SecretAskPurpose>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential: Option<BotSecretDestination>,
        /// A texted or emailed code for this site's page; answered once, never saved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        one_time_code: Option<OneTimeCodeTarget>,
        /// On a login card, the saved login this card replaces and its site.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<ReplacedLogin>,
        /// The fields a login card asks for, by label; absent means defaults.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login_fields: Option<Vec<String>>,
        /// On a login card in a shared Space: the site stays signed in for everyone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shared_browser: Option<bool>,
        /// On a fetch approval, the site an "always" answer allows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        site: Option<String>,
        /// On a fetch approval, the card may also allow every site.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        any_site: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<AskStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
        /// Composer message that durably records this answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_message_id: Option<String>,
        /// A secret request the user dismissed instead of answering.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dismissed: Option<bool>,
        /// An approval nobody answered before an unattended run's card expired.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expired: Option<bool>,
        /// A login the user used for this run only instead of saving it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remembered: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actions: Option<Vec<AskAction>>,
    },
    Choice {
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        options: Vec<ChoiceOption>,
        /// Set once the user picks an option; renders the picker as answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_id: Option<String>,
    },
    /// Inline app authorization card.
    AppConnect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        organization_connection_id: Option<String>,
        /// Absent on cards stored before connector ids.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connector_id: Option<String>,
        provider: String,
        name: String,
        description: String,
        logo: Option<String>,
        status: AppConnectStatus,
    },
    Connect {
        name: String,
        initial: String,
        color: String,
        status: ConnectStatus,
    },
    Computer {
        state: String,
        text: String,
    },
    /// Transcript card left when the bot hangs up a voice call.
    VoiceCall {
        /// Absent when the call had no client nonce to derive an id from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        title: String,
        farewell: String,
        /// Connected time the caller's client measured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_seconds: Option<i64>,
    },
    /// The bot is calling the user; the card tracks ringing to outcome.
    CallRequest {
        call_id: String,
        /// Why the bot is calling, shown on the incoming call.
        reason: String,
        /// The bot's first spoken sentence once the user answers.
        opening: String,
        status: CallRequestStatus,
        expires_at: String,
        /// Lets the answering client recover if the acceptance response is lost.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_confirmed: Option<bool>,
        /// Connected time the user's client measured after answering.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_seconds: Option<i64>,
    },
    /// A phone call the bot placed to a business for the user.
    PhoneCall {
        call_id: String,
        /// E.164 number the call went to.
        to: String,
        /// Who the bot said the number belongs to.
        to_label: String,
        goal: String,
        /// TS `PhoneCallStatus` (phone-calls domain): opaque until that child lands.
        status: serde_json::Value,
        /// TS `PhoneCallEndReason`: opaque until that child lands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_reason: Option<serde_json::Value>,
        /// The call agent's summary once it ends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
        /// What the call agent is waiting on the user for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<String>,
        lines: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_seconds: Option<i64>,
    },
    Meta {
        text: String,
    },
    FeedbackReceipt {
        report_id: String,
        report_kind: crate::bots_builtin::FeedbackKind,
        description: String,
    },
    /// A routine was created, changed, switched on or off, or deleted.
    RoutineEvent {
        change: RoutineEventChange,
        name: String,
        /// A webhook starts the routine: show its URL and the bot's key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        webhook: Option<bool>,
    },
    /// Marks a user message as what woke the bot; its text is the full prompt.
    Delivery,
    Progress {
        text: String,
        /// Provider-generated tool status rather than assistant narration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activity: Option<bool>,
        /// The person sees this text as the reply while it is written.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shown: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_tool_names: Option<Vec<String>>,
    },
    Steps {
        steps: Vec<StepEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<i64>,
        /// A quiet peer turn's collapsed work, kept in the transcript.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_inline: Option<bool>,
        /// The final peer reply for conversation retention.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_reply: Option<String>,
    },
    Subagent {
        agent_id: String,
        name: String,
        task: String,
        status: SubagentStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    ChildBot {
        bot_id: String,
        name: String,
        status: ChildBotStatus,
    },
    /// Compact card for a remote cloud coding agent.
    CloudAgent {
        agent_id: String,
        title: String,
        status: CloudAgentStatus,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest_run_id: Option<String>,
    },
    SkillDraft {
        skill_id: String,
        name: String,
        goal: String,
        playbook: SkillPlaybook,
        status: SkillDraftStatus,
    },
    /// Declarative Observable Plot spec; row limit via `chart_block_within_row_limit`.
    Chart {
        name: String,
        spec: serde_json::Value,
        data: Vec<serde_json::Value>,
    },
    Products {
        items: Vec<ProductItem>,
    },
    /// Approval card for an agent-created MCP server.
    McpApproval {
        name: String,
        server_id: String,
        /// TS `McpTransportSchema` (integrations domain): opaque string until that child lands.
        transport: String,
        endpoint: Option<String>,
        needs_oauth: bool,
        #[serde(default)]
        status: McpApprovalStatus,
    },
    ImportSetup {
        /// TS `AgentImportSetupItemSchema` entries: opaque until integrations child lands.
        items: Vec<serde_json::Value>,
        /// Set on checklists an earlier Undo retired, with `items` emptied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undone: Option<bool>,
    },
    Image {
        /// Explicit visual input requested by a confirmation-aware client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_handling: Option<serde_json::Value>,
        /// The sender kept the image in chat and excluded it from model turns.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_model: Option<bool>,
        artifact_id: String,
        mime_type: String,
        name: String,
    },
    File {
        artifact_id: String,
        mime_type: String,
        name: String,
        size: i64,
    },
    /// An MCP server's app showing one tool call.
    App {
        artifact_id: String,
        server: String,
        tool: String,
        tool_arguments: serde_json::Value,
        tool_result: serde_json::Value,
        /// TS `McpAppCspSchema` (integrations domain): opaque until that child lands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        csp: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefers_border: Option<bool>,
    },
    /// A tool's server asking the person something while its call waits.
    ToolQuestion {
        /// TS `ToolQuestionSchema` (integrations domain): opaque until that child lands.
        question: serde_json::Value,
        status: ToolQuestionStatus,
        expires_at: String,
        /// The waiting call's one-time key.
        public_key: String,
        /// The person's values sealed to `publicKey`, held until the call takes them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sealed_values: Option<String>,
    },
    /// A page the bot saved. Title and version are as sent.
    Page {
        page_id: String,
        version: i64,
        title: String,
    },
    Handoff {
        from_bot_id: String,
        to_bot_id: String,
        text: String,
        /// Links ownership transfers in one user-started group turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop: Option<i64>,
    },
    /// A group-chat message delivered into a member bot's own thread.
    ChannelMessage {
        provider: String,
        /// Per-message network when a provider spans multiple transports.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        channel_id: String,
        from_address: String,
        from_label: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop: Option<i64>,
    },
    /// Shown in the sending bot's own chat, so the user can see what it sent.
    BotMessageSent {
        to_bot_id: String,
        to_bot_name: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<BotMessageIntent>,
        /// True when delivery explicitly left the sender's chat unread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark_unread: Option<bool>,
    },
    /// Delivered into the receiving bot's own chat as the prompt that woke it.
    BotMessageReceived {
        from_bot_id: String,
        from_bot_name: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<BotMessageIntent>,
        /// Sender-thread echo this delivery answers, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        return_to_message_id: Option<String>,
        /// Links in a bot-started chain; absent when a person started it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop: Option<i64>,
        /// The update includes files on a shared computer instead of attachment blocks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_shared_files: Option<bool>,
        /// True when delivery explicitly left the recipient's chat unread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark_unread: Option<bool>,
    },
}

/// `app_connect.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppConnectStatus {
    Pending,
    Connected,
}

/// `connect.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectStatus {
    Pending,
    Connected,
}

/// `call_request.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallRequestStatus {
    Ringing,
    Answered,
    Declined,
    Missed,
}

/// `subagent.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
}

/// `child_bot.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildBotStatus {
    Created,
    Archived,
    Deleted,
}

/// `cloud_agent.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudAgentStatus {
    Running,
    Finished,
    Failed,
    Cancelled,
    Expired,
}

/// `skill_draft.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDraftStatus {
    Draft,
    Saved,
}

/// `mcp_approval.status` (TS default "pending").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum McpApprovalStatus {
    #[default]
    Pending,
    Connected,
    Dismissed,
}


/// `tool_question.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolQuestionStatus {
    Pending,
    Accepted,
    Declined,
    Expired,
}

/// TS `peerReceiptMarksUnread` on raw JSON blocks (TS takes `unknown`).
pub fn peer_receipt_marks_unread(blocks: &[serde_json::Value]) -> bool {
    blocks.iter().any(|b| {
        matches!(
            b.get("kind").and_then(|k| k.as_str()),
            Some("bot_message_received" | "bot_message_sent")
        ) && b.get("markUnread").and_then(|v| v.as_bool()) == Some(true)
    })
}

/// TS `ToolStepCallSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStepCall {
    /// The call's arguments as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// The screenshot the call returned, kept as a hidden artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ToolStepCallImage>,
    /// The call ended in an error; its result is that error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
}

/// `ToolStepCall.image`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStepCallImage {
    pub artifact_id: String,
}

/// TS `ToolHistorySchema` (stored encrypted beside the message, never in blocks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolHistory {
    /// One entry per steps block, in order; null when calls were not all kept.
    pub steps: Vec<Option<ToolHistoryStep>>,
    /// The turn this reply ended, exactly as sent/answered (opaque, runtime-written).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

/// One `ToolHistory.steps[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolHistoryStep {
    pub tool: String,
    pub calls: Vec<ToolStepCall>,
}

/// A step as a run replays it: the UI step plus its tool and kept calls when it has them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryToolStep {
    #[serde(flatten)]
    pub step: StepEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<Vec<ToolStepCall>>,
}

/// TS `isModelImageBlock`: an image block that goes to the model (`skipModel` absent).
pub fn is_model_image_block(block: &MessageBlock) -> bool {
    match block {
        MessageBlock::Image { skip_model, .. } => skip_model != &Some(true),
        _ => false,
    }
}

/// TS `consecutiveImageRun`: the run of consecutive pictures starting at `index`,
/// or None when `index` is not a picture or not the first of its run.
pub fn consecutive_image_run<'a, T>(
    items: &'a [T],
    index: usize,
    is_picture: &dyn Fn(&T) -> bool,
    kind_is_image: &dyn Fn(&T) -> bool,
) -> Option<Vec<&'a T>> {
    let matches = |item: Option<&T>| item.map(|i| kind_is_image(i) && is_picture(i)) == Some(true);
    let first = items.get(index)?;
    if !matches(Some(first)) || matches(items.get(index.wrapping_sub(1)).filter(|_| index > 0)) {
        return None;
    }
    let mut pictures = vec![first];
    for item in items.iter().skip(index + 1) {
        if matches(Some(item)) {
            pictures.push(item);
        } else {
            break;
        }
    }
    Some(pictures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_wire_kinds_and_chart_limit() {
        let b: MessageBlock =
            serde_json::from_value(serde_json::json!({"kind":"text","text":"hi"})).unwrap();
        assert!(matches!(b, MessageBlock::Text { .. }));
        let v = serde_json::to_value(&MessageBlock::Delivery).unwrap();
        assert_eq!(v["kind"], "delivery");
        let bot_msg: MessageBlock = serde_json::from_value(
            serde_json::json!({"kind":"bot_message_received","fromBotId":"b1","fromBotName":"A","text":"x","markUnread":true}),
        )
        .unwrap();
        let out = serde_json::to_value(&bot_msg).unwrap();
        assert_eq!(out["kind"], "bot_message_received");
        assert_eq!(out["fromBotId"], "b1");
        assert!(!chart_block_within_row_limit(
            5000,
            &serde_json::json!({"data":[1]})
        ));
        assert!(chart_block_within_row_limit(
            4999,
            &serde_json::json!({"data":[1]})
        ));
    }

    #[test]
    fn peer_receipt_and_settings_values() {
        let blocks = vec![serde_json::json!({"kind":"bot_message_sent","markUnread":true})];
        assert!(peer_receipt_marks_unread(&blocks));
        let mut v = BotSettingsValues::default();
        assert!(validate_bot_settings_values(&v).is_ok());
        v.model_provider = Some(Some("x".repeat(81)));
        assert!(validate_bot_settings_values(&v).is_err());
    }
}
