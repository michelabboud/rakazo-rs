//! Wave 9 batch 2 skills procedures: the still-missing taught-skill
//! lifecycle (`skills.start/stop/updateDraft/save/testRun`), catalog
//! writes (`agentSkills.create/update/remove`) and account availability
//! (`availability.set/items/chooseForSpace`) from the Wave-7 gap
//! inventory. `skills.list/get` and `agentSkills.list/get` stay in
//! `rpc_rrsm` (its seeded store); this module owns the write surface
//! with its own seeded in-memory store, mirroring the RS siblings.
//! TS sources: `apps/api/src/routes/memory.ts` (skills/agentSkills
//! handlers) over `apps/api/src/bots/taught-skills.ts` and
//! `apps/api/src/bots/agent-skills.ts`, `apps/api/src/routes/availability.ts`
//! over `apps/api/src/spaces/name-claims.ts`, plus
//! `packages/core/src/skills/{teach-playbook,agent-skill}.ts` and
//! `packages/adapters/src/bots/teaching-session.ts` (playbook build,
//! recording finalization); contracts `packages/contracts/src/skills/*`
//! and `account/space-availability.ts`.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC `{"json": ...}`
//! envelope with typed `{code,message,status}` errors. Offline seams
//! (TODO wave-8 Postgres/actor swap): a single fixture actor owns every
//! seeded row, so recorder/editor isolation, computer leases/sandbox
//! provisioning in `skills.start`, thread draft-card messages, routine
//! renames and secret settling are no-ops here; recorded *steps* are
//! data — `skills.testRun` only mints a queued run record whose prompt
//! carries the safe-test wording and never executes the playbook.
//! SKILL.md frontmatter is parsed/emitted with a scalar-only YAML subset
//! (no yaml crate in this crate): plain/quoted scalars and block scalars
//! for extra keys, nested maps/lists are a typed BAD_REQUEST.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    ids::Id,
    skills::{
        AccountItem, AgentSkill, AgentSkillSource, AvailabilityKind, ChooseForSpaceInput,
        CreateAgentSkillInput, MAX_SKILL_FILE_BYTES, MAX_SKILL_FILE_PATH_LENGTH,
        SaveTaughtSkillInput, SetAvailabilityInput, SkillIdInput, SkillPlaybook, SkillTestRunInput,
        SpaceAvailability, StartTeachingInput, TaughtSkill, TaughtSkillStatus, TeachRecording,
        TeachRecordingEvent, TeachRecordingEventKind, TeachSnapshot, UpdateAgentSkillInput,
        UpdateDraftInput,
    },
};
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_SPACE: &str = "space_fixture";
/// TS `teachRecordingTtlMs` default: 10 minutes.
const TEACH_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_SKILL_CONTENT_CHARS: usize = 100_000;
const MAX_SKILL_FILES: usize = 40;
const MAX_SKILL_FILES_TOTAL_BYTES: usize = 400_000;

const DEFAULT_WHEN_TO_USE: &str = "When the user asks to repeat the demonstrated task.";
const DEFAULT_STEP: &str = "Repeat the demonstrated workflow using the same navigation pattern.";
const DEFAULT_WHAT_TO_RETURN: &str =
    "A short summary of what was completed and where outputs were saved.";
const DEFAULT_APPROVAL: &str = "Do not send messages, spend money, publish content, or delete \
data without explicit user approval.";
const DEFAULT_FAILURE: &str =
    "If a step fails or the expected screen is not visible, stop and ask the user before retrying.";
const REDACTED_INPUT: &str = "[redacted input]";

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| SEED_TIME.to_string())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn parse_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn entity_not_found(procedure: &str, kind: &str, entity_id: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{procedure}: {kind} {entity_id} not found"),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

/// TS `name.trim().toLowerCase()` equality for skill names/slugs.
fn name_eq(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// JS number formatting for recording coordinates/amounts (`10`, `10.5`).
fn num_fmt(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn redact_sensitive_text(text: &str) -> String {
    let lower = text.trim().to_lowercase();
    // TS: /password|secret|token|api[_-]?key/i searched in the trimmed text.
    if lower.contains("password")
        || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("apikey")
        || lower.contains("api-key")
        || lower.contains("api_key")
    {
        REDACTED_INPUT.to_owned()
    } else {
        text.to_owned()
    }
}

struct Drag {
    button: String,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
}

fn describe_pointer(event: &TeachRecordingEvent) -> String {
    let action = event.event_type.as_deref().unwrap_or("click");
    let button = event.button.as_deref().unwrap_or("left");
    let x = event.x.unwrap_or(0.0);
    let y = event.y.unwrap_or(0.0);
    if action == "move" {
        return format!("Move pointer to ({}, {}).", num_fmt(x), num_fmt(y));
    }
    if action == "down" {
        return format!("Press {button} button at ({}, {}).", num_fmt(x), num_fmt(y));
    }
    format!(
        "{} {button} button at ({}, {}).",
        if action == "click" { "Click" } else { action },
        num_fmt(x),
        num_fmt(y)
    )
}

fn scroll_direction(value: Option<&str>) -> &'static str {
    match value {
        Some("up") => "up",
        Some("left") => "left",
        Some("right") => "right",
        _ => "down",
    }
}

fn describe_scroll(event: &TeachRecordingEvent) -> String {
    let direction = scroll_direction(event.event_type.as_deref());
    let amount: f64 = event
        .text
        .as_deref()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .unwrap_or(3.0);
    let at = match (event.x, event.y) {
        (Some(x), Some(y)) => format!(" at ({}, {})", num_fmt(x), num_fmt(y)),
        _ => String::new(),
    };
    if amount.is_finite() && amount > 1.0 {
        format!("Scroll {direction} {} times{at}.", num_fmt(amount))
    } else {
        format!("Scroll {direction}{at}.")
    }
}

/// Port of `buildPlaybookFromRecording` (teach-playbook.ts), including
/// typed-buffer flushing, drag coalescing and sensitive redaction.
#[allow(unused_assignments)]
fn build_playbook_from_recording(
    goal: &str,
    events: &[TeachRecordingEvent],
    snapshots: &[TeachSnapshot],
) -> SkillPlaybook {
    let mut steps: Vec<String> = Vec::new();
    let mut typed = String::new();
    let mut typed_sensitive = false;
    let mut drag: Option<Drag> = None;

    // Closures cannot all borrow the locals mutably at once; the flush
    // helpers below are inlined at each TS call site via small macros'
    // worth of repetition kept explicit for parity with the source.
    macro_rules! flush_typed {
        () => {
            if !typed.is_empty() {
                let text = redact_sensitive_text(&typed);
                if !text.is_empty() {
                    steps.push(format!("Type {}.", serde_json::to_string(&text).unwrap()));
                }
                typed.clear();
            }
        };
    }
    macro_rules! flush_sensitive {
        () => {
            if typed_sensitive {
                steps.push(format!(
                    "Type {}.",
                    serde_json::to_string(REDACTED_INPUT).unwrap()
                ));
                typed_sensitive = false;
            }
        };
    }
    macro_rules! flush_pending {
        () => {{
            flush_typed!();
            flush_sensitive!();
        }};
    }
    macro_rules! flush_drag {
        () => {
            if let Some(drag) = drag.take() {
                let moved = (drag.to_x - drag.from_x).hypot(drag.to_y - drag.from_y) >= 8.0;
                steps.push(if moved {
                    format!(
                        "Drag {} button from ({}, {}) to ({}, {}).",
                        drag.button,
                        num_fmt(drag.from_x),
                        num_fmt(drag.from_y),
                        num_fmt(drag.to_x),
                        num_fmt(drag.to_y)
                    )
                } else {
                    format!(
                        "Click {} button at ({}, {}).",
                        drag.button,
                        num_fmt(drag.from_x),
                        num_fmt(drag.from_y)
                    )
                });
            }
        };
    }

    for event in events {
        if event.kind == TeachRecordingEventKind::Key {
            if event.sensitive == Some(true) {
                flush_drag!();
                flush_typed!();
                typed_sensitive = true;
                continue;
            }
            let Some(key) = event.key.as_deref() else {
                continue;
            };
            flush_drag!();
            if key.chars().count() == 1 {
                flush_sensitive!();
                typed.push_str(key);
                continue;
            }
            flush_pending!();
            steps.push(format!("Press key: {key}."));
            continue;
        }
        flush_pending!();
        match event.kind {
            TeachRecordingEventKind::Pointer => {
                let action = event.event_type.as_deref().unwrap_or("click");
                let button = event.button.as_deref().unwrap_or("left").to_owned();
                let x = event.x.unwrap_or(0.0);
                let y = event.y.unwrap_or(0.0);
                if action == "down" {
                    flush_drag!();
                    drag = Some(Drag {
                        button,
                        from_x: x,
                        from_y: y,
                        to_x: x,
                        to_y: y,
                    });
                    continue;
                }
                if action == "move" && drag.is_some() {
                    if let Some(drag) = drag.as_mut() {
                        drag.to_x = x;
                        drag.to_y = y;
                    }
                    continue;
                }
                if action == "up" {
                    if drag.is_some() {
                        if let Some(drag) = drag.as_mut() {
                            drag.to_x = x;
                            drag.to_y = y;
                        }
                        flush_drag!();
                    } else {
                        steps.push(describe_pointer(event));
                    }
                    continue;
                }
                flush_drag!();
                steps.push(describe_pointer(event));
            }
            TeachRecordingEventKind::Clipboard => {
                flush_drag!();
                let text = if event.sensitive == Some(true) {
                    REDACTED_INPUT.to_owned()
                } else if let Some(text) = event.text.as_deref().filter(|t| !t.is_empty()) {
                    redact_sensitive_text(text)
                } else {
                    String::new()
                };
                if !text.is_empty() {
                    steps.push(format!("Paste or type: {text}."));
                }
            }
            TeachRecordingEventKind::Scroll => {
                flush_drag!();
                steps.push(describe_scroll(event));
            }
            _ => flush_drag!(),
        }
    }
    flush_pending!();
    flush_drag!();

    if steps.is_empty() {
        steps.push(DEFAULT_STEP.to_owned());
    }
    let how_to_check = match snapshots.last().map(|s| s.summary.as_str()) {
        Some(summary) if !summary.is_empty() => {
            format!("The final screen should match: {summary}.")
        }
        _ => "Confirm the outcome matches the user's goal before reporting success.".to_owned(),
    };
    SkillPlaybook {
        when_to_use: if goal.trim().is_empty() {
            DEFAULT_WHEN_TO_USE.to_owned()
        } else {
            goal.trim().to_owned()
        },
        inputs: if goal.trim().is_empty() {
            Vec::new()
        } else {
            vec![goal.trim().to_owned()]
        },
        steps,
        how_to_check,
        what_to_return: DEFAULT_WHAT_TO_RETURN.to_owned(),
        approval_boundaries: DEFAULT_APPROVAL.to_owned(),
        failure_handling: DEFAULT_FAILURE.to_owned(),
    }
}

/// Port of `formatSkillRunPrompt` (test runs carry the safe-test line;
/// this module only ever formats, never executes, the prompt).
fn format_skill_run_prompt(name: &str, playbook: &SkillPlaybook) -> String {
    let mut lines: Vec<String> = vec![
        format!("Run taught skill: {name}"),
        "This is a safe test run. Do not send, spend, delete, or publish anything.".to_owned(),
        format!("When to use: {}", playbook.when_to_use),
    ];
    if !playbook.inputs.is_empty() {
        lines.push(format!("Inputs: {}", playbook.inputs.join("; ")));
    }
    lines.push("Steps:".to_owned());
    for (index, step) in playbook.steps.iter().enumerate() {
        lines.push(format!("{}. {step}", index + 1));
    }
    lines.push(format!("How to check: {}", playbook.how_to_check));
    lines.push(format!("Return: {}", playbook.what_to_return));
    lines.push(format!(
        "Approval boundaries: {}",
        playbook.approval_boundaries
    ));
    lines.push(format!("Failure handling: {}", playbook.failure_handling));
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A personal MCP server in the availability store (accounts follow
/// their server; plugin servers follow their install).
#[derive(Clone)]
struct ServerItem {
    id: Id,
    name: String,
    slug: String,
    account_of: Option<Id>,
    install_id: Option<Id>,
    availability: SpaceAvailability,
}

#[derive(Clone)]
struct InstallItem {
    id: Id,
    name: String,
    availability: SpaceAvailability,
}

/// A `skills.testRun` record. Offline it never leaves `queued`:
/// nothing in this module executes playbooks, tasks or runs.
#[allow(dead_code)]
struct TestRunRecord {
    run_id: String,
    skill_id: String,
    prompt: String,
    status: &'static str,
}

#[derive(Default)]
struct Inner {
    taught_skills: Vec<TaughtSkill>,
    agent_skills: Vec<AgentSkill>,
    skill_files: HashMap<String, BTreeMap<String, String>>,
    hidden_builtins: HashSet<String>,
    servers: Vec<ServerItem>,
    installs: Vec<InstallItem>,
    /// Spaces the fixture actor belongs to (membership seam).
    owned_spaces: Vec<Id>,
    test_runs: Vec<TestRunRecord>,
    next_taught: u64,
    next_agent: u64,
    next_run: u64,
    next_lease: u64,
}

/// In-memory skills2 store. TODO(wave-8+): replace with Postgres stores.
pub struct Skills2Store {
    inner: Mutex<Inner>,
}

impl Default for Skills2Store {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl Skills2Store {
    pub fn new_seeded() -> Self {
        let inner = Inner {
            taught_skills: seed_taught_skills(),
            agent_skills: seed_agent_skills(),
            servers: seed_servers(),
            installs: seed_installs(),
            owned_spaces: vec![
                id_of(FIXTURE_SPACE),
                id_of("space_other"),
                id_of("space_third"),
            ],
            ..Default::default()
        };
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one skills2 procedure. Unknown domain/procedure pairs
    /// are the typed NOT_FOUND the generic rpc.rs dispatch answers.
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("skills", "start") => self.skills_start(input),
            ("skills", "stop") => self.skills_stop(input),
            ("skills", "updateDraft") => self.skills_update_draft(input),
            ("skills", "save") => self.skills_save(input),
            ("skills", "testRun") => self.skills_test_run(input),
            ("agentSkills", "create") => self.agent_skills_create(input),
            ("agentSkills", "update") => self.agent_skills_update(input),
            ("agentSkills", "remove") => self.agent_skills_remove(input),
            ("availability", "set") => self.availability_set(input),
            ("availability", "items") => self.availability_items(),
            ("availability", "chooseForSpace") => self.availability_choose_for_space(input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

fn avail(all_spaces: bool, space_ids: &[&str]) -> SpaceAvailability {
    SpaceAvailability {
        all_spaces,
        space_ids: space_ids.iter().map(|s| id_of(s)).collect(),
    }
}

fn ev_pointer_click(x: f64, y: f64) -> TeachRecordingEvent {
    TeachRecordingEvent {
        at: SEED_TIME.to_owned(),
        kind: TeachRecordingEventKind::Pointer,
        x: Some(x),
        y: Some(y),
        button: Some("left".to_owned()),
        event_type: Some("click".to_owned()),
        key: None,
        text: None,
        summary: None,
        sensitive: None,
    }
}

fn ev_key(key: &str) -> TeachRecordingEvent {
    TeachRecordingEvent {
        at: SEED_TIME.to_owned(),
        kind: TeachRecordingEventKind::Key,
        x: None,
        y: None,
        button: None,
        event_type: None,
        key: Some(key.to_owned()),
        text: None,
        summary: None,
        sensitive: None,
    }
}

fn seed_taught_skills() -> Vec<TaughtSkill> {
    vec![
        TaughtSkill {
            id: id_of("taught_fixture_onboard"),
            bot_id: id_of("bot_fixture_chief"),
            name: "Onboarding flow".to_owned(),
            goal: "Teach the onboarding flow".to_owned(),
            status: TaughtSkillStatus::Draft,
            playbook: SkillPlaybook {
                when_to_use: "When a new user arrives".to_owned(),
                inputs: vec!["workspace url".to_owned()],
                steps: vec!["Open the workspace".to_owned()],
                how_to_check: "The welcome page is visible".to_owned(),
                what_to_return: "A short confirmation".to_owned(),
                approval_boundaries: "Ask before sending mail".to_owned(),
                failure_handling: "Stop and report".to_owned(),
            },
            recording: TeachRecording {
                events: Vec::new(),
                snapshots: Vec::new(),
                control_lease_id: None,
            },
            started_at: Some(SEED_TIME.to_owned()),
            expires_at: None,
            stopped_at: None,
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        TaughtSkill {
            id: id_of("taught_fixture_recording"),
            bot_id: id_of("bot_fixture_helper"),
            name: String::new(),
            goal: "File the expense report".to_owned(),
            status: TaughtSkillStatus::Recording,
            playbook: build_playbook_from_recording("File the expense report", &[], &[]),
            recording: TeachRecording {
                events: vec![
                    ev_pointer_click(10.0, 20.0),
                    ev_key("h"),
                    ev_key("i"),
                    TeachRecordingEvent {
                        at: SEED_TIME.to_owned(),
                        kind: TeachRecordingEventKind::Scroll,
                        x: None,
                        y: None,
                        button: None,
                        event_type: Some("down".to_owned()),
                        key: None,
                        text: Some("2".to_owned()),
                        summary: None,
                        sensitive: None,
                    },
                ],
                snapshots: vec![TeachSnapshot {
                    at: SEED_TIME.to_owned(),
                    summary: "Expense form shown".to_owned(),
                    hash: None,
                }],
                control_lease_id: Some("lease_fixture_recording".to_owned()),
            },
            started_at: Some(SEED_TIME.to_owned()),
            // Far-future expiry so the seeded lesson stays live offline.
            expires_at: Some("2099-01-01T00:00:00.000Z".to_owned()),
            stopped_at: None,
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        TaughtSkill {
            id: id_of("taught_fixture_expired"),
            bot_id: id_of("bot_fixture_expired"),
            name: String::new(),
            goal: "Reboot the router".to_owned(),
            status: TaughtSkillStatus::Recording,
            playbook: build_playbook_from_recording("Reboot the router", &[], &[]),
            recording: TeachRecording {
                events: vec![ev_pointer_click(3.0, 4.0)],
                snapshots: Vec::new(),
                control_lease_id: Some("lease_fixture_expired".to_owned()),
            },
            started_at: Some(SEED_TIME.to_owned()),
            expires_at: Some(SEED_TIME.to_owned()),
            stopped_at: None,
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
    ]
}

/// Built-in catalog names (`builtin:<name>` ids). Bodies are adapters
/// content; offline only the names/ids drive conflict + hide rules.
const BUILTIN_SKILLS: [(&str, &str, &str); 2] = [
    (
        "builtin:Grill Me",
        "Grill Me",
        "Interview me relentlessly about a plan or design until we align.",
    ),
    (
        "builtin:Rakazo",
        "Rakazo",
        "What Rakazo is and how to use it: chat apps, computers, billing, hosting",
    ),
];

fn user_added_availability() -> SpaceAvailability {
    avail(true, &[FIXTURE_SPACE])
}

fn seed_agent_skills() -> Vec<AgentSkill> {
    vec![
        AgentSkill {
            id: id_of("skill_fixture_email"),
            name: "Email triage".to_owned(),
            description: "Sort the inbox by sender and urgency".to_owned(),
            content: "---\nname: Email triage\ndescription: Sort the inbox by sender and \
urgency\n---\n\nRead every unread message."
                .to_owned(),
            source: AgentSkillSource::User,
            read_only: false,
            organization: None,
            install_id: None,
            availability: Some(avail(false, &[FIXTURE_SPACE])),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        AgentSkill {
            id: id_of("skill_fixture_standup"),
            name: "Daily standup".to_owned(),
            description: "Collect updates for the standup".to_owned(),
            content: "---\nname: Daily standup\ndescription: Collect updates for the \
standup\n---\n\nAsk each member for their update."
                .to_owned(),
            source: AgentSkillSource::User,
            read_only: false,
            organization: None,
            install_id: None,
            availability: Some(avail(false, &[FIXTURE_SPACE, "space_other"])),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        AgentSkill {
            id: id_of("skill_fixture_plugin_search"),
            name: "Plugin search".to_owned(),
            description: "Search through a plugin".to_owned(),
            content: "---\nname: Plugin search\ndescription: Search through a plugin\n---\n\
\nUse the plugin search tool."
                .to_owned(),
            source: AgentSkillSource::Plugin,
            read_only: true,
            organization: None,
            install_id: Some(id_of("install_fixture_plugin")),
            availability: Some(user_added_availability()),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
    ]
}

fn seed_servers() -> Vec<ServerItem> {
    vec![
        ServerItem {
            id: id_of("mcp_fixture_tracker"),
            name: "Tracker".to_owned(),
            slug: "tracker".to_owned(),
            account_of: None,
            install_id: None,
            availability: avail(false, &[FIXTURE_SPACE, "space_other"]),
        },
        ServerItem {
            id: id_of("mcp_fixture_tracker_account"),
            name: "Tracker account".to_owned(),
            slug: "tracker-account".to_owned(),
            account_of: Some(id_of("mcp_fixture_tracker")),
            install_id: None,
            availability: avail(false, &[FIXTURE_SPACE, "space_other"]),
        },
        ServerItem {
            id: id_of("mcp_fixture_plugin_search"),
            name: "Plugin search".to_owned(),
            slug: "plugin-search".to_owned(),
            account_of: None,
            install_id: Some(id_of("install_fixture_plugin")),
            availability: user_added_availability(),
        },
    ]
}

fn seed_installs() -> Vec<InstallItem> {
    vec![InstallItem {
        id: id_of("install_fixture_plugin"),
        name: "Fixture plugin".to_owned(),
        availability: user_added_availability(),
    }]
}

/// TS `expireTeachingSessionIfNeeded`: a recording past `expiresAt`
/// finalizes to a draft (reason `expired`) on next touch.
fn expire_recordings(inner: &mut Inner, only_skill: Option<&Id>) {
    let now = now_ms();
    for skill in inner.taught_skills.iter_mut() {
        if skill.status != TaughtSkillStatus::Recording {
            continue;
        }
        if only_skill.is_some_and(|id| id != &skill.id) {
            continue;
        }
        let expired = skill
            .expires_at
            .as_deref()
            .and_then(parse_ms)
            .is_some_and(|exp| exp <= now);
        if !expired {
            continue;
        }
        skill.playbook = build_playbook_from_recording(
            &skill.goal.clone(),
            &skill.recording.events.clone(),
            &skill.recording.snapshots.clone(),
        );
        skill.status = TaughtSkillStatus::Draft;
        skill.stopped_at = Some(now_iso());
    }
}

fn taught_index(inner: &Inner, skill_id: &Id) -> Option<usize> {
    inner.taught_skills.iter().position(|s| &s.id == skill_id)
}

/// TS `givenName`: a blank/whitespace-only name counts as no name.
fn given_name(name: Option<&str>) -> Option<String> {
    name.map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
}

impl Skills2Store {
    fn skills_start(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: StartTeachingInput = parse(input, "skills.start")?;
        // Contract: goal is 1..=4000 chars (offline seams: bot existence,
        // graphical-computer and lease checks stay with the adapters).
        if parsed.goal.is_empty() || parsed.goal.chars().count() > 4000 {
            return Err(bad_request(
                "skills.start: goal must be between 1 and 4000 characters",
            ));
        }
        let mut inner = self.lock();
        expire_recordings(&mut inner, None);
        if inner.taught_skills.iter().any(|skill| {
            skill.bot_id == parsed.bot_id && skill.status == TaughtSkillStatus::Recording
        }) {
            return Err(conflict("A teaching session is already active"));
        }
        inner.next_taught += 1;
        inner.next_lease += 1;
        let started_ms = now_ms();
        let now = iso_ms(started_ms);
        let skill = TaughtSkill {
            id: id_of(&format!("taught_skills2_{}", inner.next_taught)),
            bot_id: parsed.bot_id.clone(),
            name: String::new(),
            goal: parsed.goal.clone(),
            status: TaughtSkillStatus::Recording,
            playbook: build_playbook_from_recording(&parsed.goal, &[], &[]),
            recording: TeachRecording {
                events: Vec::new(),
                snapshots: Vec::new(),
                control_lease_id: Some(format!("lease_skills2_{}", inner.next_lease)),
            },
            started_at: Some(now.clone()),
            expires_at: Some(iso_ms(started_ms + TEACH_TTL_MS)),
            stopped_at: None,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.taught_skills.push(skill.clone());
        Ok(to_value(&skill))
    }

    fn skills_stop(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SkillIdInput = parse(input, "skills.stop")?;
        let mut inner = self.lock();
        expire_recordings(&mut inner, Some(&parsed.skill_id));
        let index = taught_index(&inner, &parsed.skill_id)
            .ok_or_else(|| entity_not_found("skills.stop", "skill", parsed.skill_id.as_str()))?;
        let skill = &mut inner.taught_skills[index];
        match skill.status {
            TaughtSkillStatus::Draft | TaughtSkillStatus::Saved => {
                // Stopping a finished lesson just returns it (TS releases
                // the recorder's control lease, a no-op in this store).
                Ok(to_value(&skill.clone()))
            }
            TaughtSkillStatus::Recording | TaughtSkillStatus::Drafting => {
                skill.playbook = build_playbook_from_recording(
                    &skill.goal.clone(),
                    &skill.recording.events.clone(),
                    &skill.recording.snapshots.clone(),
                );
                skill.status = TaughtSkillStatus::Draft;
                skill.stopped_at = Some(now_iso());
                skill.updated_at = now_iso();
                Ok(to_value(&skill.clone()))
            }
        }
    }

    fn skills_update_draft(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateDraftInput = parse(input, "skills.updateDraft")?;
        let mut inner = self.lock();
        let index = taught_index(&inner, &parsed.skill_id).ok_or_else(|| {
            entity_not_found("skills.updateDraft", "skill", parsed.skill_id.as_str())
        })?;
        let skill = &mut inner.taught_skills[index];
        if !matches!(
            skill.status,
            TaughtSkillStatus::Draft | TaughtSkillStatus::Saved
        ) {
            return Err(bad_request("Skill is not editable yet"));
        }
        if let Some(name) = given_name(parsed.name.as_deref()) {
            skill.name = name;
        }
        skill.playbook = parsed.playbook.clone();
        skill.updated_at = now_iso();
        Ok(to_value(&skill.clone()))
    }

    fn skills_save(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SaveTaughtSkillInput = parse(input, "skills.save")?;
        let mut inner = self.lock();
        let index = taught_index(&inner, &parsed.skill_id)
            .ok_or_else(|| entity_not_found("skills.save", "skill", parsed.skill_id.as_str()))?;
        let skill = &mut inner.taught_skills[index];
        if !matches!(
            skill.status,
            TaughtSkillStatus::Draft | TaughtSkillStatus::Saved
        ) {
            return Err(bad_request("Finish recording before saving"));
        }
        let fallback = if skill.name.trim().is_empty() {
            skill.goal.trim().chars().take(80).collect::<String>()
        } else {
            skill.name.clone()
        };
        skill.name = given_name(parsed.name.as_deref()).unwrap_or(fallback);
        skill.status = TaughtSkillStatus::Saved;
        skill.updated_at = now_iso();
        Ok(to_value(&skill.clone()))
    }

    fn skills_test_run(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SkillTestRunInput = parse(input, "skills.testRun")?;
        let mut inner = self.lock();
        let index = taught_index(&inner, &parsed.skill_id)
            .ok_or_else(|| entity_not_found("skills.testRun", "skill", parsed.skill_id.as_str()))?;
        let skill = &inner.taught_skills[index];
        if !matches!(
            skill.status,
            TaughtSkillStatus::Draft | TaughtSkillStatus::Saved
        ) {
            return Err(bad_request("Skill must be saved or drafted first"));
        }
        let fallback_name = if skill.name.is_empty() {
            skill.goal.chars().take(80).collect::<String>()
        } else {
            skill.name.clone()
        };
        let prompt = parsed
            .prompt
            .clone()
            .unwrap_or_else(|| format_skill_run_prompt(&fallback_name, &skill.playbook));
        inner.next_run += 1;
        let run_id = format!("run_skills2_{}", inner.next_run);
        inner.test_runs.push(TestRunRecord {
            run_id: run_id.clone(),
            skill_id: parsed.skill_id.as_str().to_owned(),
            prompt,
            status: "queued",
        });
        Ok(json!({ "runId": run_id }))
    }
}

struct ParsedSkillMd {
    name: String,
    description: String,
    body: String,
    extra: BTreeMap<String, String>,
}

fn ensure_content_limit(content: &str) -> Result<String, RpcError> {
    if content.chars().count() > MAX_SKILL_CONTENT_CHARS {
        return Err(bad_request(
            "Skill content must be at most 100000 characters.",
        ));
    }
    Ok(content.to_owned())
}

fn validate_skill_fields(name: &str, description: &str) -> Result<(), RpcError> {
    if name.trim().is_empty() {
        return Err(bad_request("Skill name is required."));
    }
    if description.trim().is_empty() {
        return Err(bad_request("Skill description is required."));
    }
    if name.trim().chars().count() > 80 {
        return Err(bad_request("Skill name must be at most 80 characters."));
    }
    if description.trim().chars().count() > 2000 {
        return Err(bad_request(
            "Skill description must be at most 2000 characters.",
        ));
    }
    Ok(())
}

/// Scalar-only YAML value for one frontmatter line (see module docs).
fn parse_frontmatter_scalar(raw: &str, key: &str) -> String {
    let value = raw.trim();
    // TS legacy repair: a literal `null` name/description stays the string.
    if (key == "name" || key == "description") && value == "null" {
        return "null".to_owned();
    }
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        if let Ok(parsed) = serde_json::from_str::<String>(value) {
            return parsed;
        }
        let inner = &value[1..value.len() - 1];
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    // YAML plain scalars end at a ` #` comment.
    let plain = match value.find(" #") {
        Some(index) => value[..index].trim_end(),
        None => value,
    };
    plain.to_owned()
}

fn emit_yaml_scalar(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.trim() != value
        || value.contains(": ")
        || value.ends_with(':')
        || value.contains(" #")
        || value.contains('\n')
        || value
            .chars()
            .next()
            .is_some_and(|c| "-?:,[]{}#&*!|>'\"%@`".contains(c))
        || value.chars().any(|c| c.is_control());
    if needs_quote {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
    } else {
        value.to_owned()
    }
}

/// Port of `parseSkillMd`/`buildSkillMd` for scalar frontmatter.
fn parse_skill_md(content: &str) -> Result<ParsedSkillMd, RpcError> {
    let trimmed = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let invalid_fence = || bad_request("SKILL.md must start with YAML frontmatter (--- ... ---).");
    // Opening fence: `^\s*---[ \t]*\r?\n`.
    let mut rest = trimmed.trim_start();
    if !rest.starts_with("---") {
        return Err(invalid_fence());
    }
    rest = &rest[3..];
    rest = rest.trim_start_matches([' ', '\t']);
    let Some(after_open) = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
    else {
        return Err(invalid_fence());
    };
    // Closing fence line: `---[ \t]*` at a line start, then newline/EOF.
    let mut frontmatter_end: Option<usize> = None;
    let mut body_start: Option<usize> = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        let candidate = bare;
        let is_fence = {
            // The TS fence is exactly `---` plus optional spaces/tabs.
            let after_dashes = candidate.strip_prefix("---").unwrap_or("");
            candidate.starts_with("---") && after_dashes.chars().all(|c| c == ' ' || c == '\t')
        };
        if is_fence {
            frontmatter_end = Some(offset);
            body_start = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }
    let (Some(frontmatter_end), Some(body_start)) = (frontmatter_end, body_start) else {
        return Err(invalid_fence());
    };
    let frontmatter_text = &after_open[..frontmatter_end];
    let body_raw = &after_open[body_start..];
    let body = body_raw
        .strip_prefix("\r\n")
        .or_else(|| body_raw.strip_prefix('\n'))
        .unwrap_or(body_raw)
        .to_owned();

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut lines = frontmatter_text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err(bad_request("Invalid SKILL.md frontmatter."));
        }
        let Some(colon) = line.find(':') else {
            return Err(bad_request("Invalid SKILL.md frontmatter."));
        };
        let key = line[..colon].trim().to_owned();
        let raw_value = line[colon + 1..].trim();
        if key.is_empty() {
            return Err(bad_request("Invalid SKILL.md frontmatter."));
        }
        let value = if raw_value.starts_with('|') || raw_value.starts_with('>') {
            let folded = raw_value.starts_with('>');
            let mut block: Vec<&str> = Vec::new();
            while let Some(next) = lines.peek() {
                if next.trim().is_empty() || next.starts_with([' ', '\t']) {
                    block.push(next.trim());
                    lines.next();
                } else {
                    break;
                }
            }
            if folded {
                block.join(" ")
            } else {
                block.join("\n")
            }
        } else if raw_value.is_empty() {
            // Nested map/list value: outside the scalar subset.
            return Err(bad_request("Invalid SKILL.md frontmatter."));
        } else {
            parse_frontmatter_scalar(raw_value, &key)
        };
        fields.insert(key, value);
    }

    let name = fields.get("name").cloned().unwrap_or_default();
    let description = fields.get("description").cloned().unwrap_or_default();
    if name.trim().is_empty() {
        return Err(bad_request("SKILL.md frontmatter requires name."));
    }
    if description.trim().is_empty() {
        return Err(bad_request("SKILL.md frontmatter requires description."));
    }
    if name.chars().count() > 80 {
        return Err(bad_request("Skill name must be at most 80 characters."));
    }
    if description.chars().count() > 2000 {
        return Err(bad_request(
            "Skill description must be at most 2000 characters.",
        ));
    }
    let mut extra = fields;
    extra.remove("name");
    extra.remove("description");
    Ok(ParsedSkillMd {
        name: name.trim().to_owned(),
        description: description.trim().to_owned(),
        body,
        extra,
    })
}

fn build_skill_md(
    name: &str,
    description: &str,
    body: &str,
    extra: &BTreeMap<String, String>,
) -> Result<String, RpcError> {
    validate_skill_fields(name, description)?;
    let mut out = String::from("---\n");
    out.push_str(&format!("name: {}\n", emit_yaml_scalar(name.trim())));
    out.push_str(&format!(
        "description: {}\n",
        emit_yaml_scalar(description.trim())
    ));
    for (key, value) in extra {
        out.push_str(&format!("{key}: {}\n", emit_yaml_scalar(value)));
    }
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    out.push_str("---\n");
    if body.starts_with('\n') {
        out.push_str(body);
    } else {
        out.push('\n');
        out.push_str(body);
    }
    Ok(out)
}

struct ResolvedSkill {
    name: String,
    description: String,
    content: String,
}

/// Port of `resolveSkillContent` (agent-skills.ts).
fn resolve_skill_content(
    content: Option<&str>,
    name: Option<&str>,
    description: Option<&str>,
    body: Option<&str>,
    prior: Option<&AgentSkill>,
) -> Result<ResolvedSkill, RpcError> {
    if let Some(content) = content.filter(|c| !c.trim().is_empty()) {
        let parsed = parse_skill_md(content)?;
        let rebuilt = build_skill_md(
            &parsed.name,
            &parsed.description,
            &parsed.body,
            &parsed.extra,
        )?;
        return Ok(ResolvedSkill {
            name: parsed.name,
            description: parsed.description,
            content: ensure_content_limit(&rebuilt)?,
        });
    }
    let prior_parsed = prior.and_then(|p| parse_skill_md(&p.content).ok());
    let resolved_name = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| prior_parsed.as_ref().map(|p| p.name.clone()))
        .unwrap_or_default();
    let resolved_description = description
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| prior_parsed.as_ref().map(|p| p.description.clone()))
        .unwrap_or_default();
    let resolved_body = body
        .map(str::to_owned)
        .or_else(|| prior_parsed.as_ref().map(|p| p.body.clone()))
        .unwrap_or_default();
    if resolved_name.is_empty() || resolved_description.is_empty() {
        return Err(bad_request(
            "Provide content (SKILL.md) or name + description (+ optional body)",
        ));
    }
    let extra = prior_parsed
        .as_ref()
        .map(|p| p.extra.clone())
        .unwrap_or_default();
    let built = build_skill_md(
        &resolved_name,
        &resolved_description,
        &resolved_body,
        &extra,
    )?;
    let validated = parse_skill_md(&built)?;
    let rebuilt = build_skill_md(
        &validated.name,
        &validated.description,
        &validated.body,
        &validated.extra,
    )?;
    Ok(ResolvedSkill {
        name: validated.name,
        description: validated.description,
        content: ensure_content_limit(&rebuilt)?,
    })
}

fn availability_overlaps(a: &SpaceAvailability, b: &SpaceAvailability) -> bool {
    a.all_spaces || b.all_spaces || a.space_ids.iter().any(|id| b.space_ids.contains(id))
}

const SKILL_NAME_CONFLICT: &str = "A skill with that name already exists in one of these spaces.";
const SERVER_NAME_CONFLICT: &str =
    "An MCP server with that name already exists in one of these spaces.";

/// TS `assertNameFreeWhereAvailable` for skills (owner rows only).
fn assert_skill_name_free(
    inner: &Inner,
    name: &str,
    availability: &SpaceAvailability,
    exclude: Option<&Id>,
) -> Result<(), RpcError> {
    let taken = inner.agent_skills.iter().any(|skill| {
        skill.source == AgentSkillSource::User
            && skill.organization.is_none()
            && exclude.is_none_or(|excluded| &skill.id != excluded)
            && name_eq(&skill.name, name)
            && skill
                .availability
                .as_ref()
                .is_some_and(|own| availability_overlaps(own, availability))
    });
    if taken {
        Err(conflict(SKILL_NAME_CONFLICT))
    } else {
        Ok(())
    }
}

/// TS `assertNameFreeWhereAvailable` for MCP servers (by slug).
fn assert_server_slug_free(
    inner: &Inner,
    slug: &str,
    availability: &SpaceAvailability,
    exclude: Option<&Id>,
) -> Result<(), RpcError> {
    let taken = inner.servers.iter().any(|server| {
        exclude.is_none_or(|excluded| &server.id != excluded)
            && server.slug == slug
            && availability_overlaps(&server.availability, availability)
    });
    if taken {
        Err(conflict(SERVER_NAME_CONFLICT))
    } else {
        Ok(())
    }
}

fn builtin_name_taken(inner: &Inner, name: &str, include_hidden: bool) -> bool {
    BUILTIN_SKILLS.iter().any(|(_, builtin_name, _)| {
        name_eq(builtin_name, name)
            && (include_hidden || !inner.hidden_builtins.contains(&builtin_name.to_lowercase()))
    })
}

/// Contract `AgentSkillFileInput` refinement (agent-skills.ts zod schema,
/// enforced here because serde does not run zod refinements).
fn validate_skill_file(path: &str, content: &str) -> Result<(), RpcError> {
    let path_bad = path.is_empty()
        || path.chars().count() > MAX_SKILL_FILE_PATH_LENGTH
        || path == "skill.md"
        || path.to_lowercase() == "skill.md"
        || path
            .chars()
            .any(|c| c == '\\' || c == ':' || c == '%' || c == '?' || c == '#' || c.is_control())
        || path.split('/').any(|segment| {
            segment.is_empty() || segment == "." || segment == ".." || segment.trim() != segment
        });
    if path_bad {
        return Err(bad_request("Use a relative file path within the skill."));
    }
    if content
        .chars()
        .any(|c| c.is_control() && c != '\t' && c != '\n' && c != '\r')
    {
        return Err(bad_request("Skill files must contain plain text."));
    }
    if content.len() > MAX_SKILL_FILE_BYTES {
        return Err(bad_request(
            "Skill files must be at most 100000 UTF-8 bytes each.",
        ));
    }
    Ok(())
}

impl Skills2Store {
    fn agent_skills_create(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateAgentSkillInput = parse(input, "agentSkills.create")?;
        let resolved = resolve_skill_content(
            parsed.content.as_deref(),
            parsed.name.as_deref(),
            parsed.description.as_deref(),
            parsed.body.as_deref(),
            None,
        )?;
        let organization = parsed.organization == Some(true);
        let mut inner = self.lock();
        if builtin_name_taken(&inner, &resolved.name, organization) {
            return Err(conflict("A skill with that name already exists."));
        }
        if !organization {
            assert_skill_name_free(&inner, &resolved.name, &user_added_availability(), None)?;
        }
        inner.next_agent += 1;
        let now = now_iso();
        let skill = AgentSkill {
            id: id_of(&format!("skill_skills2_{}", inner.next_agent)),
            name: resolved.name,
            description: resolved.description,
            content: resolved.content,
            source: AgentSkillSource::User,
            read_only: false,
            organization: organization.then_some(true),
            install_id: None,
            // mapAgentSkill: organization rows carry `organization: true`
            // and no availability; personal rows carry availability only.
            availability: if organization {
                None
            } else {
                Some(user_added_availability())
            },
            created_at: now.clone(),
            updated_at: now,
        };
        inner.agent_skills.push(skill.clone());
        Ok(to_value(&skill))
    }

    fn agent_skills_update(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateAgentSkillInput = parse(input, "agentSkills.update")?;
        let edits_document = parsed.content.is_some()
            || parsed.name.is_some()
            || parsed.description.is_some()
            || parsed.body.is_some();
        // Contract superRefine runs before the handler in TS.
        if parsed.file.is_some() && edits_document {
            return Err(bad_request(
                "Update the skill file separately from the skill document.",
            ));
        }
        if parsed.file.is_none() && !edits_document {
            return Err(bad_request("Provide at least one field to update"));
        }
        if let Some(file) = &parsed.file {
            validate_skill_file(&file.path, &file.content)?;
        }
        let mut inner = self.lock();
        let index = inner
            .agent_skills
            .iter()
            .position(|skill| skill.id == parsed.skill_id)
            .ok_or_else(|| {
                entity_not_found("agentSkills.update", "skill", parsed.skill_id.as_str())
            })?;
        if let Some(file) = &parsed.file {
            return self.update_skill_file(&mut inner, index, file);
        }
        let existing = inner.agent_skills[index].clone();
        if existing.source != AgentSkillSource::User {
            return Err(bad_request("Builtin and plugin skills are read-only."));
        }
        let resolved = resolve_skill_content(
            parsed.content.as_deref(),
            parsed.name.as_deref(),
            parsed.description.as_deref(),
            parsed.body.as_deref(),
            Some(&existing),
        )?;
        let renamed = !name_eq(&existing.name, &resolved.name);
        let organization = existing.organization.is_some();
        if renamed && builtin_name_taken(&inner, &resolved.name, organization) {
            return Err(conflict("A skill with that name already exists."));
        }
        if renamed
            && !organization
            && let Some(availability) = &existing.availability
        {
            assert_skill_name_free(&inner, &resolved.name, availability, Some(&existing.id))?;
        }
        let skill = &mut inner.agent_skills[index];
        skill.name = resolved.name;
        skill.description = resolved.description;
        skill.content = resolved.content;
        skill.updated_at = now_iso();
        Ok(to_value(&skill.clone()))
    }

    fn update_skill_file(
        &self,
        inner: &mut Inner,
        index: usize,
        file: &rakazo_contracts::skills::AgentSkillFileInput,
    ) -> Result<Value, RpcError> {
        let skill_id = inner.agent_skills[index].id.as_str().to_owned();
        if inner.agent_skills[index].source != AgentSkillSource::User {
            return Err(bad_request("Only custom skills can have files updated."));
        }
        let current = inner
            .skill_files
            .get(&skill_id)
            .cloned()
            .unwrap_or_default();
        if current.get(&file.path).is_some_and(|c| c == &file.content) {
            return Ok(to_value(&inner.agent_skills[index].clone()));
        }
        let mut next = current;
        next.insert(file.path.clone(), file.content.clone());
        if next.len() > MAX_SKILL_FILES {
            return Err(bad_request(format!(
                "A skill can have at most {MAX_SKILL_FILES} files."
            )));
        }
        let total_bytes: usize = next.values().map(|text| text.len()).sum();
        if total_bytes > MAX_SKILL_FILES_TOTAL_BYTES {
            return Err(bad_request(format!(
                "Skill files can use at most {MAX_SKILL_FILES_TOTAL_BYTES} UTF-8 bytes in total."
            )));
        }
        inner.skill_files.insert(skill_id, next);
        inner.agent_skills[index].updated_at = now_iso();
        Ok(to_value(&inner.agent_skills[index].clone()))
    }

    fn agent_skills_remove(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SkillIdInput = parse(input, "agentSkills.remove")?;
        let shown = parsed.skill_id.as_str().to_owned();
        if let Some(id) = shown.strip_prefix("builtin:") {
            let _ = id;
            let mut inner = self.lock();
            let builtin = BUILTIN_SKILLS
                .iter()
                .find(|(builtin_id, _, _)| *builtin_id == shown);
            let Some((_, name, _)) = builtin else {
                return Err(entity_not_found("agentSkills.remove", "skill", &shown));
            };
            inner.hidden_builtins.insert(name.to_lowercase());
            return Ok(json!({ "ok": true }));
        }
        let mut inner = self.lock();
        let index = inner
            .agent_skills
            .iter()
            .position(|skill| skill.id == parsed.skill_id)
            .ok_or_else(|| entity_not_found("agentSkills.remove", "skill", &shown))?;
        if inner.agent_skills[index].source != AgentSkillSource::User {
            return Err(bad_request("Builtin and plugin skills are read-only."));
        }
        let removed = inner.agent_skills.remove(index);
        inner.skill_files.remove(removed.id.as_str());
        Ok(json!({ "ok": true }))
    }
}

/// TS `placeAsSystem` home pick + normalization on the stored
/// `{allSpaces, spaceIds:[home, ...rest]}` representation (the DB keeps
/// home in the row and the rest in `availableIn`; shapes agree).
fn place_availability(home: &Id, requested: &SpaceAvailability) -> SpaceAvailability {
    let mut deduped: Vec<Id> = Vec::new();
    for space_id in &requested.space_ids {
        if !deduped.contains(space_id) {
            deduped.push(space_id.clone());
        }
    }
    let fixture = id_of(FIXTURE_SPACE);
    let new_home = if requested.all_spaces || deduped.contains(home) {
        home.clone()
    } else if deduped.contains(&fixture) {
        fixture
    } else {
        deduped.first().cloned().unwrap_or_else(|| home.clone())
    };
    let mut space_ids = vec![new_home.clone()];
    for space_id in deduped {
        if space_id != new_home {
            space_ids.push(space_id);
        }
    }
    SpaceAvailability {
        all_spaces: requested.all_spaces,
        space_ids,
    }
}

fn assert_owned_spaces(inner: &Inner, space_ids: &[Id]) -> Result<(), RpcError> {
    for space_id in space_ids {
        if !inner.owned_spaces.contains(space_id) {
            return Err(entity_not_found(
                "availability.set",
                "space",
                space_id.as_str(),
            ));
        }
    }
    Ok(())
}

/// Apply one placement (plus install parts / server accounts, which
/// follow their install/server in TS) after name asserts pass.
fn apply_placement(
    inner: &mut Inner,
    kind: AvailabilityKind,
    item_id: &Id,
    next: &SpaceAvailability,
) {
    match kind {
        AvailabilityKind::Skill => {
            if let Some(skill) = inner.agent_skills.iter_mut().find(|s| &s.id == item_id) {
                skill.availability = Some(next.clone());
            }
        }
        AvailabilityKind::McpServer => {
            for server in inner.servers.iter_mut() {
                if &server.id == item_id || server.account_of.as_ref() == Some(item_id) {
                    server.availability = next.clone();
                }
            }
        }
        AvailabilityKind::Install => {
            if let Some(install) = inner.installs.iter_mut().find(|i| &i.id == item_id) {
                install.availability = next.clone();
            }
            for skill in inner.agent_skills.iter_mut() {
                if skill.install_id.as_ref() == Some(item_id) {
                    skill.availability = Some(next.clone());
                }
            }
            for server in inner.servers.iter_mut() {
                if server.install_id.as_ref() == Some(item_id) {
                    server.availability = next.clone();
                }
            }
        }
    }
}

/// Name asserts for one placement, mirroring `placeAsSystem` order:
/// skill by name, server (+accounts) by slug, install parts by name/slug.
fn assert_placement_name_free(
    inner: &Inner,
    kind: AvailabilityKind,
    item_id: &Id,
    next: &SpaceAvailability,
) -> Result<(), RpcError> {
    match kind {
        AvailabilityKind::Skill => {
            let skill = inner
                .agent_skills
                .iter()
                .find(|s| &s.id == item_id)
                .expect("caller resolved the skill");
            assert_skill_name_free(inner, &skill.name.clone(), next, Some(item_id))
        }
        AvailabilityKind::McpServer => {
            let rows: Vec<(Id, String)> = inner
                .servers
                .iter()
                .filter(|s| &s.id == item_id || s.account_of.as_ref() == Some(item_id))
                .map(|s| (s.id.clone(), s.slug.clone()))
                .collect();
            for (row_id, slug) in rows {
                assert_server_slug_free(inner, &slug, next, Some(&row_id))?;
            }
            Ok(())
        }
        AvailabilityKind::Install => {
            for skill in inner
                .agent_skills
                .iter()
                .filter(|s| s.install_id.as_ref() == Some(item_id))
            {
                assert_skill_name_free(inner, &skill.name.clone(), next, Some(&skill.id.clone()))?;
            }
            for server in inner
                .servers
                .iter()
                .filter(|s| s.install_id.as_ref() == Some(item_id))
            {
                assert_server_slug_free(
                    inner,
                    &server.slug.clone(),
                    next,
                    Some(&server.id.clone()),
                )?;
            }
            Ok(())
        }
    }
}

impl Skills2Store {
    fn availability_set(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetAvailabilityInput = parse(input, "availability.set")?;
        if parsed.availability.space_ids.is_empty() {
            return Err(bad_request("Choose a space"));
        }
        let mut inner = self.lock();
        assert_owned_spaces(&inner, &parsed.availability.space_ids)?;
        let fixture_space = id_of(FIXTURE_SPACE);
        let (item_id, home) = match parsed.kind {
            AvailabilityKind::Skill => {
                let skill = inner
                    .agent_skills
                    .iter()
                    .find(|s| {
                        s.id == parsed.id
                            && s.source == AgentSkillSource::User
                            && s.organization.is_none()
                    })
                    .ok_or_else(|| {
                        entity_not_found("availability.set", "skill", parsed.id.as_str())
                    })?;
                let home = skill
                    .availability
                    .as_ref()
                    .and_then(|a| a.space_ids.first().cloned())
                    .unwrap_or_else(|| fixture_space.clone());
                (parsed.id.clone(), home)
            }
            AvailabilityKind::McpServer => {
                let server = inner
                    .servers
                    .iter()
                    .find(|s| s.id == parsed.id && s.install_id.is_none())
                    .ok_or_else(|| {
                        entity_not_found("availability.set", "mcpServer", parsed.id.as_str())
                    })?;
                if server.account_of.is_some() {
                    return Err(bad_request(
                        "An MCP account is available wherever its server is.",
                    ));
                }
                (
                    parsed.id.clone(),
                    server
                        .availability
                        .space_ids
                        .first()
                        .cloned()
                        .unwrap_or_else(|| fixture_space.clone()),
                )
            }
            AvailabilityKind::Install => {
                let install = inner
                    .installs
                    .iter()
                    .find(|i| i.id == parsed.id)
                    .ok_or_else(|| {
                        entity_not_found("availability.set", "install", parsed.id.as_str())
                    })?;
                (
                    parsed.id.clone(),
                    install
                        .availability
                        .space_ids
                        .first()
                        .cloned()
                        .unwrap_or_else(|| fixture_space.clone()),
                )
            }
        };
        let next = place_availability(&home, &parsed.availability);
        assert_placement_name_free(&inner, parsed.kind, &item_id, &next)?;
        apply_placement(&mut inner, parsed.kind, &item_id, &next);
        Ok(to_value(&next))
    }

    fn availability_items(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mut items: Vec<AccountItem> = Vec::new();
        // TS `ownItems` order: installs, servers, skills; each by name asc.
        let mut installs: Vec<&InstallItem> = inner.installs.iter().collect();
        installs.sort_by(|a, b| a.name.cmp(&b.name));
        for install in installs {
            items.push(AccountItem {
                kind: AvailabilityKind::Install,
                id: install.id.clone(),
                name: install.name.clone(),
                availability: install.availability.clone(),
            });
        }
        let mut servers: Vec<&ServerItem> = inner
            .servers
            .iter()
            .filter(|s| s.install_id.is_none() && s.account_of.is_none())
            .collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        for server in servers {
            items.push(AccountItem {
                kind: AvailabilityKind::McpServer,
                id: server.id.clone(),
                name: server.name.clone(),
                availability: server.availability.clone(),
            });
        }
        let mut skills: Vec<&AgentSkill> = inner
            .agent_skills
            .iter()
            .filter(|s| {
                s.source == AgentSkillSource::User
                    && s.organization.is_none()
                    && s.availability.is_some()
            })
            .collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        for skill in skills {
            items.push(AccountItem {
                kind: AvailabilityKind::Skill,
                id: skill.id.clone(),
                name: skill.name.clone(),
                availability: skill.availability.clone().expect("filtered above"),
            });
        }
        Ok(to_value(&items))
    }

    fn availability_choose_for_space(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ChooseForSpaceInput = parse(input, "availability.chooseForSpace")?;
        if parsed.items.len() > 500 {
            return Err(bad_request(
                "availability.chooseForSpace input is invalid: items must contain at most 500 entries",
            ));
        }
        let mut inner = self.lock();
        if !inner.owned_spaces.contains(&parsed.space_id) {
            return Err(entity_not_found(
                "availability.chooseForSpace",
                "space",
                parsed.space_id.as_str(),
            ));
        }
        let others: Vec<Id> = inner
            .owned_spaces
            .iter()
            .filter(|space| *space != &parsed.space_id)
            .cloned()
            .collect();
        let chosen: HashSet<String> = parsed
            .items
            .iter()
            .map(|item| format!("{:?}:{}", item.kind, item.id.as_str()))
            .collect();
        // Snapshot own items in `items` order, then place each change.
        let snapshot: Vec<(AvailabilityKind, Id, SpaceAvailability)> = {
            let mut rows: Vec<(AvailabilityKind, Id, SpaceAvailability)> = Vec::new();
            for install in &inner.installs {
                rows.push((
                    AvailabilityKind::Install,
                    install.id.clone(),
                    install.availability.clone(),
                ));
            }
            for server in inner
                .servers
                .iter()
                .filter(|s| s.install_id.is_none() && s.account_of.is_none())
            {
                rows.push((
                    AvailabilityKind::McpServer,
                    server.id.clone(),
                    server.availability.clone(),
                ));
            }
            for skill in inner.agent_skills.iter().filter(|s| {
                s.source == AgentSkillSource::User
                    && s.organization.is_none()
                    && s.availability.is_some()
            }) {
                rows.push((
                    AvailabilityKind::Skill,
                    skill.id.clone(),
                    skill.availability.clone().expect("filtered above"),
                ));
            }
            rows
        };
        for (kind, item_id, current) in snapshot {
            let here = current.all_spaces || current.space_ids.contains(&parsed.space_id);
            let want = chosen.contains(&format!("{:?}:{}", kind, item_id.as_str()));
            if want == here {
                continue;
            }
            let next_requested = if want {
                let mut space_ids = current.space_ids.clone();
                if !space_ids.contains(&parsed.space_id) {
                    space_ids.push(parsed.space_id.clone());
                }
                SpaceAvailability {
                    all_spaces: false,
                    space_ids,
                }
            } else {
                SpaceAvailability {
                    all_spaces: false,
                    space_ids: if current.all_spaces {
                        others.clone()
                    } else {
                        current
                            .space_ids
                            .iter()
                            .filter(|space| *space != &parsed.space_id)
                            .cloned()
                            .collect()
                    },
                }
            };
            // An item only in this space has nowhere else to stay.
            if next_requested.space_ids.is_empty() {
                continue;
            }
            let home = current
                .space_ids
                .first()
                .cloned()
                .unwrap_or_else(|| id_of(FIXTURE_SPACE));
            let next = place_availability(&home, &next_requested);
            assert_placement_name_free(&inner, kind, &item_id, &next)?;
            apply_placement(&mut inner, kind, &item_id, &next);
        }
        Ok(json!({ "ok": true }))
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` param route in rpc.rs (matchit priority).
fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Skills2Store>> {
    post(
        move |State(store): State<Arc<Skills2Store>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Skills2Store>,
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
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the skills2 procedures with a freshly seeded store baked in.
pub fn router() -> Router {
    router_with_store(Arc::new(Skills2Store::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<Skills2Store>) -> Router {
    Router::new()
        .route("/rpc/skills/start", procedure_route("skills", "start"))
        .route("/rpc/skills/stop", procedure_route("skills", "stop"))
        .route(
            "/rpc/skills/updateDraft",
            procedure_route("skills", "updateDraft"),
        )
        .route("/rpc/skills/save", procedure_route("skills", "save"))
        .route("/rpc/skills/testRun", procedure_route("skills", "testRun"))
        .route(
            "/rpc/agentSkills/create",
            procedure_route("agentSkills", "create"),
        )
        .route(
            "/rpc/agentSkills/update",
            procedure_route("agentSkills", "update"),
        )
        .route(
            "/rpc/agentSkills/remove",
            procedure_route("agentSkills", "remove"),
        )
        .route(
            "/rpc/availability/set",
            procedure_route("availability", "set"),
        )
        .route(
            "/rpc/availability/items",
            procedure_route("availability", "items"),
        )
        .route(
            "/rpc/availability/chooseForSpace",
            procedure_route("availability", "chooseForSpace"),
        )
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> Skills2Store {
        Skills2Store::new_seeded()
    }

    fn playbook_json(steps: &[&str]) -> Value {
        json!({
            "whenToUse": "When asked",
            "inputs": ["thing"],
            "steps": steps,
            "howToCheck": "Check it",
            "whatToReturn": "Done",
            "approvalBoundaries": "Ask first",
            "failureHandling": "Stop"
        })
    }

    #[test]
    fn taught_lifecycle_start_stop_draft_save_testrun_never_runs() {
        let store = store();
        // start: recording with a 10-minute expiry and the default playbook.
        let started = store
            .dispatch(
                "skills",
                "start",
                &json!({"botId": "bot_fixture_chief", "goal": "File expenses"}),
            )
            .unwrap();
        assert_eq!(started["status"], "recording");
        assert_eq!(started["name"], "");
        assert_eq!(
            started["playbook"]["steps"][0],
            "Repeat the demonstrated workflow using the same navigation pattern."
        );
        let skill_id = started["id"].as_str().unwrap().to_owned();
        let ttl_ms = parse_ms(started["expiresAt"].as_str().unwrap()).unwrap()
            - parse_ms(started["startedAt"].as_str().unwrap()).unwrap();
        assert_eq!(ttl_ms, TEACH_TTL_MS);
        // One live lesson per bot; a recording cannot be edited/saved/tested.
        let err = store
            .dispatch(
                "skills",
                "start",
                &json!({"botId": "bot_fixture_chief", "goal": "Again"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "A teaching session is already active");
        for (procedure, input, message) in [
            (
                "updateDraft",
                json!({"skillId": skill_id, "playbook": playbook_json(&["x"])}),
                "Skill is not editable yet",
            ),
            (
                "save",
                json!({"skillId": skill_id}),
                "Finish recording before saving",
            ),
            (
                "testRun",
                json!({"skillId": skill_id}),
                "Skill must be saved or drafted first",
            ),
        ] {
            let err = store.dispatch("skills", procedure, &input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{procedure}");
            assert_eq!(err.message, message, "{procedure}");
        }
        // stop on the fresh recording: draft from the (empty) recording.
        let stopped = store
            .dispatch("skills", "stop", &json!({"skillId": skill_id}))
            .unwrap();
        assert_eq!(stopped["status"], "draft");
        assert!(stopped["stoppedAt"].is_string());

        // stop on the seeded recording builds steps from recorded events.
        let drafted = store
            .dispatch(
                "skills",
                "stop",
                &json!({"skillId": "taught_fixture_recording"}),
            )
            .unwrap();
        assert_eq!(drafted["status"], "draft");
        let steps: Vec<&str> = drafted["playbook"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step.as_str().unwrap())
            .collect();
        assert_eq!(
            steps,
            vec![
                "Click left button at (10, 20).",
                "Type \"hi\".",
                "Scroll down 2 times."
            ]
        );
        assert_eq!(
            drafted["playbook"]["howToCheck"],
            "The final screen should match: Expense form shown."
        );
        // updateDraft renames + replaces the playbook, staying draft.
        let updated = store
            .dispatch(
                "skills",
                "updateDraft",
                &json!({
                    "skillId": "taught_fixture_recording",
                    "name": "Expense filing",
                    "playbook": playbook_json(&["Open expenses", "Submit"])
                }),
            )
            .unwrap();
        assert_eq!(updated["name"], "Expense filing");
        assert_eq!(updated["status"], "draft");
        assert_eq!(updated["playbook"]["steps"][1], "Submit");
        // testRun on a draft mints a queued run only; the playbook is
        // formatted into the safe-test prompt and never executed.
        let run = store
            .dispatch(
                "skills",
                "testRun",
                &json!({"skillId": "taught_fixture_recording"}),
            )
            .unwrap();
        assert!(run["runId"].as_str().unwrap().starts_with("run_skills2_"));
        // save keeps the edited name; a blank name counts as no name.
        let saved = store
            .dispatch(
                "skills",
                "save",
                &json!({"skillId": "taught_fixture_recording", "name": "  "}),
            )
            .unwrap();
        assert_eq!(saved["status"], "saved");
        assert_eq!(saved["name"], "Expense filing");
        // Editing a saved skill keeps it saved; explicit prompt wins.
        let edited = store
            .dispatch(
                "skills",
                "updateDraft",
                &json!({
                    "skillId": "taught_fixture_recording",
                    "playbook": playbook_json(&["Only step"])
                }),
            )
            .unwrap();
        assert_eq!(edited["status"], "saved");
        assert_eq!(edited["name"], "Expense filing");
        let run2 = store
            .dispatch(
                "skills",
                "testRun",
                &json!({"skillId": "taught_fixture_recording", "prompt": "Custom prompt"}),
            )
            .unwrap();
        assert_ne!(run2["runId"], run["runId"]);

        let inner = store.lock();
        assert_eq!(inner.test_runs.len(), 2);
        let first = &inner.test_runs[0];
        assert_eq!(first.run_id, run["runId"].as_str().unwrap());
        assert_eq!(first.status, "queued");
        assert_eq!(first.skill_id, "taught_fixture_recording");
        assert!(first.prompt.starts_with("Run taught skill: Expense filing"));
        assert!(
            first.prompt.contains(
                "This is a safe test run. Do not send, spend, delete, or publish anything."
            ),
            "{}",
            first.prompt
        );
        assert!(first.prompt.contains("1. Open expenses"));
        assert!(first.prompt.contains("2. Submit"));
        assert_eq!(inner.test_runs[1].prompt, "Custom prompt");
        assert_eq!(inner.test_runs[1].status, "queued");
    }

    #[test]
    fn taught_save_name_fallback_and_expired_stop() {
        let store = store();
        // Seeded draft has a name: saving without one keeps it.
        let saved = store
            .dispatch(
                "skills",
                "save",
                &json!({"skillId": "taught_fixture_onboard"}),
            )
            .unwrap();
        assert_eq!(saved["name"], "Onboarding flow");
        assert_eq!(saved["status"], "saved");
        // Unknown skill is a typed NOT_FOUND on every taught procedure.
        for (procedure, input) in [
            ("stop", json!({"skillId": "taught_nope"})),
            ("save", json!({"skillId": "taught_nope"})),
            ("testRun", json!({"skillId": "taught_nope"})),
            (
                "updateDraft",
                json!({"skillId": "taught_nope", "playbook": playbook_json(&["x"])}),
            ),
        ] {
            let err = store.dispatch("skills", procedure, &input).unwrap_err();
            assert_eq!(err.code, "NOT_FOUND", "{procedure}");
            assert_eq!(err.status, 404, "{procedure}");
        }
        // An expired recording finalizes to a draft on stop.
        let stopped = store
            .dispatch(
                "skills",
                "stop",
                &json!({"skillId": "taught_fixture_expired"}),
            )
            .unwrap();
        assert_eq!(stopped["status"], "draft");
        assert_eq!(
            stopped["playbook"]["steps"][0],
            "Click left button at (3, 4)."
        );
        // Goal bounds come from the contract (1..=4000).
        let err = store
            .dispatch(
                "skills",
                "start",
                &json!({"botId": "bot_fixture_chief", "goal": ""}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Name fallback: unnamed draft saves under the goal (max 80 chars).
        let long_goal = "x".repeat(120);
        let started = store
            .dispatch(
                "skills",
                "start",
                &json!({"botId": "bot_fixture_long", "goal": long_goal}),
            )
            .unwrap();
        let skill_id = started["id"].as_str().unwrap().to_owned();
        store
            .dispatch("skills", "stop", &json!({"skillId": skill_id}))
            .unwrap();
        let saved = store
            .dispatch("skills", "save", &json!({"skillId": skill_id}))
            .unwrap();
        assert_eq!(saved["name"], "x".repeat(80));
    }

    #[test]
    fn agent_create_from_fields_and_content() {
        let store = store();
        // name + description + body builds a SKILL.md.
        let created = store
            .dispatch(
                "agentSkills",
                "create",
                &json!({"name": "Invoice chase", "description": "Chase unpaid invoices", "body": "Send one polite reminder."}),
            )
            .unwrap();
        assert_eq!(created["source"], "user");
        assert_eq!(created["readOnly"], false);
        assert_eq!(
            created["availability"],
            json!({"allSpaces": true, "spaceIds": ["space_fixture"]})
        );
        assert!(
            created["content"]
                .as_str()
                .unwrap()
                .starts_with("---\nname: Invoice chase\ndescription: Chase unpaid invoices\n---\n\nSend one polite reminder."),
            "{}",
            created["content"]
        );
        let created_id = created["id"].as_str().unwrap().to_owned();
        // Raw SKILL.md content parses frontmatter and keeps extra keys.
        let from_content = store
            .dispatch(
                "agentSkills",
                "create",
                &json!({"content": "---\nname: Receipt sorter\ndescription: Sort receipts\nversion: 3\n---\nFile each receipt."}),
            )
            .unwrap();
        assert_eq!(from_content["name"], "Receipt sorter");
        assert!(
            from_content["content"]
                .as_str()
                .unwrap()
                .contains("version: 3"),
            "{}",
            from_content["content"]
        );
        // Organization skills carry the flag and no availability.
        let org = store
            .dispatch(
                "agentSkills",
                "create",
                &json!({"name": "Org handbook", "description": "Handbook", "organization": true}),
            )
            .unwrap();
        assert_eq!(org["organization"], true);
        assert!(org.get("availability").is_none());
        // Validation: fields, frontmatter, and length bounds.
        for (input, message) in [
            (
                json!({"name": "Only name"}),
                "Provide content (SKILL.md) or name + description (+ optional body)",
            ),
            (
                json!({"content": "# No frontmatter"}),
                "SKILL.md must start with YAML frontmatter (--- ... ---).",
            ),
            (
                json!({"name": "n".repeat(81), "description": "d"}),
                "Skill name must be at most 80 characters.",
            ),
        ] {
            let err = store.dispatch("agentSkills", "create", &input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{input}");
            assert_eq!(err.message, message, "{input}");
        }
        // Conflicts: builtin names and owner names (case-insensitive).
        for (input, message) in [
            (
                json!({"name": "grill me", "description": "d"}),
                "A skill with that name already exists.",
            ),
            (
                json!({"name": "EMAIL TRIAGE", "description": "d"}),
                "A skill with that name already exists in one of these spaces.",
            ),
            (
                json!({"name": "invoice chase", "description": "d"}),
                "A skill with that name already exists in one of these spaces.",
            ),
        ] {
            let err = store.dispatch("agentSkills", "create", &input).unwrap_err();
            assert_eq!(err.code, "CONFLICT", "{input}");
            assert_eq!(err.message, message, "{input}");
        }
        // The created skill is a normal user row in the store.
        let inner = store.lock();
        assert!(
            inner
                .agent_skills
                .iter()
                .any(|s| s.id.as_str() == created_id)
        );
    }

    #[test]
    fn agent_update_rename_files_and_readonly() {
        let store = store();
        // Partial edit: name only; description/body fall back to prior.
        let updated = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "name": "Inbox zero"}),
            )
            .unwrap();
        assert_eq!(updated["name"], "Inbox zero");
        assert_eq!(
            updated["description"],
            "Sort the inbox by sender and urgency"
        );
        assert!(
            updated["content"]
                .as_str()
                .unwrap()
                .contains("Read every unread message.")
        );
        // Rename onto a builtin or an overlapping owner name conflicts.
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "name": "Rakazo"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "A skill with that name already exists.");
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "name": "daily standup"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(
            err.message,
            "A skill with that name already exists in one of these spaces."
        );
        // Combo rules from the contract superRefine.
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email"}),
            )
            .unwrap_err();
        assert_eq!(err.message, "Provide at least one field to update");
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "name": "x", "file": {"path": "refs/a.md", "content": "hi"}}),
            )
            .unwrap_err();
        assert_eq!(
            err.message,
            "Update the skill file separately from the skill document."
        );
        // Read-only sources reject document and file edits.
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_plugin_search", "name": "x"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Builtin and plugin skills are read-only.");
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_plugin_search", "file": {"path": "a.md", "content": "hi"}}),
            )
            .unwrap_err();
        assert_eq!(err.message, "Only custom skills can have files updated.");
        // Unknown skill.
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_nope", "name": "x"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // File edits on a user skill: stored, idempotent, path-checked.
        let with_file = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "file": {"path": "refs/rules.md", "content": "# Rules"}}),
            )
            .unwrap();
        assert_eq!(with_file["name"], "Inbox zero");
        let again = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "file": {"path": "refs/rules.md", "content": "# Rules"}}),
            )
            .unwrap();
        assert_eq!(again["updatedAt"], with_file["updatedAt"]);
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_email", "file": {"path": "../escape.md", "content": "hi"}}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Use a relative file path within the skill.");
        let inner = store.lock();
        assert_eq!(
            inner.skill_files["skill_fixture_email"]["refs/rules.md"],
            "# Rules"
        );
    }

    #[test]
    fn agent_remove_user_plugin_and_builtin_hide() {
        let store = store();
        // Plugin skills are read-only.
        let err = store
            .dispatch(
                "agentSkills",
                "remove",
                &json!({"skillId": "skill_fixture_plugin_search"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Builtin and plugin skills are read-only.");
        // Unknown ids are NOT_FOUND.
        let err = store
            .dispatch("agentSkills", "remove", &json!({"skillId": "skill_nope"}))
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = store
            .dispatch("agentSkills", "remove", &json!({"skillId": "builtin:Nope"}))
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Removing a builtin hides it; removing again stays ok, and the
        // name frees up for a personal skill afterwards.
        let hidden = store
            .dispatch(
                "agentSkills",
                "remove",
                &json!({"skillId": "builtin:Rakazo"}),
            )
            .unwrap();
        assert_eq!(hidden, json!({"ok": true}));
        let hidden_again = store
            .dispatch(
                "agentSkills",
                "remove",
                &json!({"skillId": "builtin:Rakazo"}),
            )
            .unwrap();
        assert_eq!(hidden_again, json!({"ok": true}));
        let created = store
            .dispatch(
                "agentSkills",
                "create",
                &json!({"name": "Rakazo", "description": "Mine now"}),
            )
            .unwrap();
        assert_eq!(created["name"], "Rakazo");
        // Removing a user skill deletes it for good.
        let removed = store
            .dispatch(
                "agentSkills",
                "remove",
                &json!({"skillId": "skill_fixture_standup"}),
            )
            .unwrap();
        assert_eq!(removed, json!({"ok": true}));
        let err = store
            .dispatch(
                "agentSkills",
                "update",
                &json!({"skillId": "skill_fixture_standup", "name": "x"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    fn item_availability(store: &Skills2Store, kind: &str, id: &str) -> Value {
        let items = store
            .dispatch("availability", "items", &Value::Null)
            .unwrap();
        items
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == kind && item["id"] == id)
            .map(|item| item["availability"].clone())
            .unwrap_or(Value::Null)
    }

    #[test]
    fn availability_set_transitions_and_errors() {
        let store = store();
        assert_eq!(
            item_availability(&store, "skill", "skill_fixture_email"),
            json!({"allSpaces": false, "spaceIds": ["space_fixture"]})
        );
        // Move the skill to another space only: home follows the choice.
        let moved = store
            .dispatch(
                "availability",
                "set",
                &json!({"kind": "skill", "id": "skill_fixture_email", "allSpaces": false, "spaceIds": ["space_other"]}),
            )
            .unwrap();
        assert_eq!(
            moved,
            json!({"allSpaces": false, "spaceIds": ["space_other"]})
        );
        // Everywhere: home stays where it lives, chosen ids follow it.
        let everywhere = store
            .dispatch(
                "availability",
                "set",
                &json!({"kind": "skill", "id": "skill_fixture_email", "allSpaces": true, "spaceIds": ["space_fixture"]}),
            )
            .unwrap();
        assert_eq!(
            everywhere,
            json!({"allSpaces": true, "spaceIds": ["space_other", "space_fixture"]})
        );
        // Servers move with their accounts.
        let server = store
            .dispatch(
                "availability",
                "set",
                &json!({"kind": "mcpServer", "id": "mcp_fixture_tracker", "allSpaces": false, "spaceIds": ["space_third"]}),
            )
            .unwrap();
        assert_eq!(
            server,
            json!({"allSpaces": false, "spaceIds": ["space_third"]})
        );
        {
            let inner = store.lock();
            let account = inner
                .servers
                .iter()
                .find(|s| s.id.as_str() == "mcp_fixture_tracker_account")
                .unwrap();
            assert_eq!(
                account.availability,
                serde_json::from_value::<SpaceAvailability>(server.clone()).unwrap()
            );
        }
        // Errors: empty choice, foreign space, unknown/plugin items,
        // and MCP accounts (placed through their server only).
        for (input, code, message) in [
            (
                json!({"kind": "skill", "id": "skill_fixture_email", "allSpaces": false, "spaceIds": []}),
                "BAD_REQUEST",
                "Choose a space",
            ),
            (
                json!({"kind": "skill", "id": "skill_fixture_email", "allSpaces": false, "spaceIds": ["space_nope"]}),
                "NOT_FOUND",
                "availability.set: space space_nope not found",
            ),
            (
                json!({"kind": "skill", "id": "skill_nope", "allSpaces": true, "spaceIds": ["space_fixture"]}),
                "NOT_FOUND",
                "availability.set: skill skill_nope not found",
            ),
            (
                json!({"kind": "skill", "id": "skill_fixture_plugin_search", "allSpaces": true, "spaceIds": ["space_fixture"]}),
                "NOT_FOUND",
                "availability.set: skill skill_fixture_plugin_search not found",
            ),
            (
                json!({"kind": "mcpServer", "id": "mcp_fixture_tracker_account", "allSpaces": true, "spaceIds": ["space_fixture"]}),
                "BAD_REQUEST",
                "An MCP account is available wherever its server is.",
            ),
        ] {
            let err = store.dispatch("availability", "set", &input).unwrap_err();
            assert_eq!(err.code, code, "{input}");
            assert_eq!(err.message, message, "{input}");
        }
    }

    #[test]
    fn availability_items_order_and_choose_for_space() {
        let store = store();
        let items = store
            .dispatch("availability", "items", &Value::Null)
            .unwrap();
        let order: Vec<(&str, &str)> = items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["kind"].as_str().unwrap(), item["id"].as_str().unwrap()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("install", "install_fixture_plugin"),
                ("mcpServer", "mcp_fixture_tracker"),
                ("skill", "skill_fixture_standup"),
                ("skill", "skill_fixture_email"),
            ]
        );
        // Choose exactly the email skill for space_other.
        let chosen = store
            .dispatch(
                "availability",
                "chooseForSpace",
                &json!({"spaceId": "space_other", "items": [{"kind": "skill", "id": "skill_fixture_email"}]}),
            )
            .unwrap();
        assert_eq!(chosen, json!({"ok": true}));
        // Chosen: gains the space, keeps its home first.
        assert_eq!(
            item_availability(&store, "skill", "skill_fixture_email"),
            json!({"allSpaces": false, "spaceIds": ["space_fixture", "space_other"]})
        );
        // Left out: loses the space (standup, tracker) ...
        assert_eq!(
            item_availability(&store, "skill", "skill_fixture_standup"),
            json!({"allSpaces": false, "spaceIds": ["space_fixture"]})
        );
        assert_eq!(
            item_availability(&store, "mcpServer", "mcp_fixture_tracker"),
            json!({"allSpaces": false, "spaceIds": ["space_fixture"]})
        );
        // ... and an everywhere-install becomes everywhere-but-here.
        assert_eq!(
            item_availability(&store, "install", "install_fixture_plugin"),
            json!({"allSpaces": false, "spaceIds": ["space_fixture", "space_third"]})
        );
        {
            // Plugin parts followed the install.
            let inner = store.lock();
            let part = inner
                .agent_skills
                .iter()
                .find(|s| s.id.as_str() == "skill_fixture_plugin_search")
                .unwrap();
            assert_eq!(
                part.availability.clone().unwrap(),
                avail(false, &[FIXTURE_SPACE, "space_third"])
            );
        }
        // Unknown space and oversized picks are typed errors.
        let err = store
            .dispatch(
                "availability",
                "chooseForSpace",
                &json!({"spaceId": "space_nope", "items": []}),
            )
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let many: Vec<Value> = (0..501)
            .map(|_| json!({"kind": "skill", "id": "skill_fixture_email"}))
            .collect();
        let err = store
            .dispatch(
                "availability",
                "chooseForSpace",
                &json!({"spaceId": "space_other", "items": many}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // An item only in the chosen space is not removed by omission.
        store
            .dispatch(
                "availability",
                "set",
                &json!({"kind": "skill", "id": "skill_fixture_standup", "allSpaces": false, "spaceIds": ["space_third"]}),
            )
            .unwrap();
        store
            .dispatch(
                "availability",
                "chooseForSpace",
                &json!({"spaceId": "space_third", "items": []}),
            )
            .unwrap();
        assert_eq!(
            item_availability(&store, "skill", "skill_fixture_standup"),
            json!({"allSpaces": false, "spaceIds": ["space_third"]})
        );
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router_with_store(Arc::new(Skills2Store::new_seeded()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/skills/save")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"skillId":"taught_fixture_onboard"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["json"]["status"], "saved");
        assert_eq!(parsed["json"]["name"], "Onboarding flow");

        let app = router_with_store(Arc::new(Skills2Store::new_seeded()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/agentSkills/remove")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{"skillId":"skill_nope"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["code"], "NOT_FOUND");
        assert_eq!(parsed["status"], 404);
        // Dispatch-level unknown procedures stay typed NOT_FOUND, and a
        // malformed body is BAD_REQUEST through the envelope handler.
        let store = Skills2Store::new_seeded();
        let err = store.dispatch("skills", "list", &json!(null)).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let app = router_with_store(Arc::new(Skills2Store::new_seeded()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/skills/start")
                    .header("content-type", "application/json")
                    .body(Body::from("{not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
    }
}
