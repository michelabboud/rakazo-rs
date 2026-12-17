//! Approval card answers (TOOL-5 step 5, T5-22..T5-24):
//! the approval half of TS `commitAnswerRunInput` in
//! `thread-ask.ts` — answer normalization (draft and
//! instruction edits, any-site), the intended effect
//! row, standing approvals, the effect decision, and
//! the audit note the handler records after commit.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rakazo_contracts::bots::BOT_INSTRUCTIONS_MAX_LENGTH;
use rakazo_contracts::ids::is_valid_email;
use rakazo_contracts::integrations::{
    ALLOW_ANY_SITE_ANSWER, ActionApprovalMatchKind, OutgoingDraft, OutgoingDraftValues,
    ScopedBatchAction,
};
use rakazo_core::approval_effect_key::approval_effect_key;
use rakazo_core::approval_policy::standing_approval_site;
use rakazo_core::approvals::tool_allows_standing_approval;
use rakazo_core::instruction_diff::instruction_update_diff;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use super::answer::{
    AnswerInput, AuditNote, BranchOutcome, CardBranch, WaitingRun, answer_run_input,
    open_stored_blocks,
};
use super::ask_block::is_approval_ask;
use super::RunInputError;
use crate::approval_settings::{MemberScope, save_standing};

/// TS `CATALOG_APPROVAL_TOOL` (contracts outgoing-draft).
const CATALOG_APPROVAL_TOOL: &str = "__rakazoCatalogTool";

/// TS `APPROVAL_EXPIRED_RESULT`: what an expired card's
/// call returns to the bot.
fn expired_result() -> Value {
    json!({
        "error": "Nobody answered the approval request in time, so this was not done. Don't retry in this run; mention it in your reply.",
        "expired": true,
    })
}

/// One batch action a standing approval may cover.
#[derive(Clone, Debug)]
enum BatchAction {
    Name(String),
    Scoped(ScopedBatchAction),
}

/// What an Always answer saves: one site, or these tools.
#[derive(Clone, Debug)]
enum Standing {
    Site(String),
    Tools(Vec<BatchAction>),
}

/// Facts validate computed for commit.
#[derive(Debug)]
struct ApprovalState {
    /// The normalized answer (`allow`/`always`/`deny`).
    answer: String,
    effect_id: String,
    effect_kind: String,
    edited_instructions: Option<String>,
    edited_request: Option<Value>,
    edited_values: Option<OutgoingDraftValues>,
    standing: Option<Standing>,
}

/// The approval branch of `answer_in` (TS approvalAsk).
pub struct ApprovalAnswers;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn text_field<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// The stored batch actions (TS `storedBatchActions`):
/// `None` when the column holds another shape.
fn stored_batch_actions(value: &Value) -> Option<Vec<BatchAction>> {
    let items = value.as_array()?;
    items
        .iter()
        .map(|item| match item {
            Value::String(name) => Some(BatchAction::Name(name.clone())),
            Value::Object(_) => serde_json::from_value::<ScopedBatchAction>(item.clone())
                .ok()
                .map(BatchAction::Scoped),
            _ => None,
        })
        .collect()
}

/// TS `currentBatchStandingApproval`: scoped actions
/// survive only for the first scoped action's
/// connection at its current revision (shared servers
/// lock the row for share).
async fn current_batch_standing_approval(
    tx: &mut PgConnection,
    tools: Vec<BatchAction>,
) -> Result<Vec<BatchAction>, RunInputError> {
    let scoped = tools.iter().find_map(|tool| match tool {
        BatchAction::Scoped(action) => Some(action),
        BatchAction::Name(_) => None,
    });
    let Some(scoped) = scoped else {
        return Ok(tools);
    };
    let connection_id = scoped.connection_id.as_str().to_owned();
    let server = sqlx::query(
        r#"SELECT "organizationId" AS organization_id FROM mcp_servers WHERE id = $1"#,
    )
    .bind(&connection_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(server) = server else {
        return Ok(Vec::new());
    };
    let mut revision: Option<i64> = None;
    if server.get::<Option<String>, _>("organization_id").is_some() {
        let current = sqlx::query(
            "SELECT revision::bigint AS revision FROM mcp_servers WHERE id = $1 FOR SHARE",
        )
        .bind(&connection_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            return Ok(Vec::new());
        };
        revision = current.get("revision");
    }
    Ok(tools
        .into_iter()
        .filter(|tool| match tool {
            BatchAction::Scoped(action) => {
                action.connection_id.as_str() == connection_id
                    && action.connection_revision == revision
            }
            BatchAction::Name(_) => false,
        })
        .collect())
}

/// TS `connectionToolRuleValue`.
fn connection_tool_rule_value(action: &ScopedBatchAction) -> String {
    let mut body = format!(
        "{{\"connectionId\":{},\"path\":{},\"connectionName\":{}",
        serde_json::to_string(action.connection_id.as_str()).expect("id serializes"),
        serde_json::to_string(&action.path).expect("path serializes"),
        serde_json::to_string(&action.connection_name).expect("name serializes"),
    );
    if let Some(revision) = action.connection_revision {
        body.push_str(&format!(",\"connectionRevision\":{revision}"));
    }
    body.push('}');
    format!("connection-tool:{body}")
}

/// Strict TS `OutgoingDraftValues` parse of an answer's
/// `outgoingDraft` (zod strictObject per kind).
fn parse_draft_values(value: &Value) -> Option<OutgoingDraftValues> {
    let object = value.as_object()?;
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    let exact = |want: &[&str]| {
        keys.len() == want.len() && want.iter().all(|key| object.contains_key(*key))
    };
    let word = |key: &str| object.get(key).and_then(Value::as_str);
    let bounded_line = |text: &str| {
        (1..=254).contains(&utf16_len(text)) && !text.chars().any(char::is_whitespace)
    };
    let body_ok = |text: &str| utf16_len(text) <= 16_000 && !text.trim().is_empty();
    match word("kind")? {
        "email" => {
            if !exact(&["kind", "to", "subject", "body"]) {
                return None;
            }
            let (to, subject, body) = (word("to")?, word("subject")?, word("body")?);
            if !is_valid_email(to)
                || utf16_len(to) > 254
                || utf16_len(subject) > 998
                || subject.contains(['\r', '\n'])
                || utf16_len(body) > 16_000
            {
                return None;
            }
            if subject.trim().is_empty() && body.trim().is_empty() {
                return None;
            }
            Some(OutgoingDraftValues::Email {
                to: to.to_owned(),
                subject: subject.to_owned(),
                body: body.to_owned(),
            })
        }
        "message" => {
            if !exact(&["kind", "to", "body"]) {
                return None;
            }
            let (to, body) = (word("to")?, word("body")?);
            if !bounded_line(to) || !body_ok(body) {
                return None;
            }
            Some(OutgoingDraftValues::Message {
                to: to.to_owned(),
                body: body.to_owned(),
            })
        }
        "post" => {
            if !exact(&["kind", "body"]) && !exact(&["kind", "body", "replyTo"]) {
                return None;
            }
            let body = word("body")?;
            let reply_to = match object.get("replyTo") {
                None => None,
                Some(Value::String(text)) if bounded_line(text) => Some(text.clone()),
                _ => return None,
            };
            if !body_ok(body) {
                return None;
            }
            Some(OutgoingDraftValues::Post {
                reply_to,
                body: body.to_owned(),
            })
        }
        _ => None,
    }
}

/// The argument fields a draft's values map to (TS
/// `fieldValues`), in TS order. `None` is an unset
/// optional field (a post without a reply target).
fn field_values(
    draft: &OutgoingDraft,
    values: &OutgoingDraftValues,
) -> Vec<(String, Option<String>)> {
    let mut fields = Vec::new();
    if let Some(to_key) = &draft.keys.to
        && !matches!(values, OutgoingDraftValues::Post { .. })
    {
        fields.push((
            to_key.clone(),
            Some(match values {
                OutgoingDraftValues::Email { to, .. } | OutgoingDraftValues::Message { to, .. } => {
                    to.clone()
                }
                OutgoingDraftValues::Post { .. } => unreachable!(),
            }),
        ));
    }
    let body = match values {
        OutgoingDraftValues::Email { body, .. }
        | OutgoingDraftValues::Message { body, .. }
        | OutgoingDraftValues::Post { body, .. } => body.clone(),
    };
    fields.push((draft.keys.body.clone(), Some(body)));
    if let Some(subject_key) = &draft.keys.subject
        && let OutgoingDraftValues::Email { subject, .. } = values
    {
        fields.push((subject_key.clone(), Some(subject.clone())));
    }
    if let Some(reply_key) = &draft.keys.reply_to
        && let OutgoingDraftValues::Post { reply_to, .. } = values
    {
        fields.push((reply_key.clone(), reply_to.clone()));
    }
    fields
}

type ObjectMap<'a> = &'a Map<String, Value>;

/// TS `draftBatchEntry`: the single batch item and
/// its nested arguments object.
fn draft_batch_entry<'a>(
    args: ObjectMap<'a>,
    batch: &rakazo_contracts::integrations::OutgoingDraftBatch,
) -> Option<(ObjectMap<'a>, ObjectMap<'a>)> {
    let items = args.get(&batch.items)?.as_array()?;
    if items.len() != 1 {
        return None;
    }
    let item = items[0].as_object()?;
    if item.get(&batch.action).and_then(Value::as_str) != Some(&batch.operation) {
        return None;
    }
    let nested = item.get(&batch.arguments)?.as_object()?;
    Some((item, nested))
}

/// TS `edit` inside `editOutgoingDraft`: rewrite the
/// draft's fields in the call arguments, refusing
/// when the stored arguments no longer match the card.
fn edit_args(
    args: &Map<String, Value>,
    draft: &OutgoingDraft,
    values: &OutgoingDraftValues,
) -> Option<Map<String, Value>> {
    let entry = match &draft.batch {
        Some(batch) => Some(draft_batch_entry(args, batch)?),
        None => None,
    };
    let source: &Map<String, Value> = match entry {
        Some((_item, nested)) => nested,
        None => args,
    };
    let body_omitted = matches!(values, OutgoingDraftValues::Email { .. })
        && !source.contains_key(&draft.keys.body);
    for (key, expected) in field_values(draft, &draft.values) {
        let want: Option<&str> = if key == draft.keys.body && body_omitted {
            Some("")
        } else {
            expected.as_deref()
        };
        let held = match source.get(&key) {
            Some(Value::String(text)) => Some(text.as_str()),
            Some(_) => return None,
            None => None,
        };
        if held != want {
            return None;
        }
    }
    let mut updated = source.clone();
    for (key, value) in field_values(draft, values) {
        match value {
            Some(text) => {
                updated.insert(key, Value::String(text));
            }
            None => {
                updated.remove(&key);
            }
        }
    }
    if body_omitted
        && matches!(values, OutgoingDraftValues::Email { body, .. } if body.is_empty())
    {
        updated.remove(&draft.keys.body);
    }
    match (&draft.batch, entry) {
        (Some(batch), Some((item, _nested))) => {
            let mut new_item = item.clone();
            new_item.insert(batch.arguments.clone(), Value::Object(updated));
            let mut rebuilt = args.clone();
            rebuilt.insert(
                batch.items.clone(),
                Value::Array(vec![Value::Object(new_item)]),
            );
            Some(rebuilt)
        }
        _ => Some(updated),
    }
}

/// TS `editOutgoingDraft`: the edited values and the
/// request to store, or `None` when the answer is not
/// a usable draft edit of this request.
fn edit_outgoing_draft(
    request: &Value,
    draft: &OutgoingDraft,
    answer: &str,
) -> Option<(OutgoingDraftValues, Value)> {
    let decoded: Value = serde_json::from_str(answer).ok()?;
    let object = decoded.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let answered = parse_draft_values(object.get("outgoingDraft")?)?;
    // The card edits a post's words, never which post
    // it answers.
    let values = match (&answered, &draft.values) {
        (
            OutgoingDraftValues::Post { body, .. },
            OutgoingDraftValues::Post { reply_to, .. },
        ) => OutgoingDraftValues::Post {
            reply_to: reply_to.clone(),
            body: body.clone(),
        },
        (OutgoingDraftValues::Email { .. }, OutgoingDraftValues::Email { .. })
        | (OutgoingDraftValues::Message { .. }, OutgoingDraftValues::Message { .. }) => answered,
        _ => return None,
    };
    if !matches!(
        (&values, &draft.values),
        (OutgoingDraftValues::Email { .. }, OutgoingDraftValues::Email { .. })
            | (OutgoingDraftValues::Message { .. }, OutgoingDraftValues::Message { .. })
            | (OutgoingDraftValues::Post { .. }, OutgoingDraftValues::Post { .. })
    ) {
        return None;
    }
    let args_of = |value: &Value| value.as_object().cloned();
    if !request.is_array() {
        let args = args_of(request)?;
        let edited = edit_args(&args, draft, &values)?;
        return Some((values, Value::Object(edited)));
    }
    let items = request.as_array()?;
    let bound = items.len() == 3
        && items[0].as_str() == Some(CATALOG_APPROVAL_TOOL)
        && items[1].as_str() == Some("direct")
        && items[2]
            .as_object()
            .is_some_and(|payload| payload.get("route").and_then(Value::as_object).is_some());
    if bound {
        let mut payload = items[2].as_object()?.clone();
        let args = payload.get("args")?.as_object()?;
        let edited = edit_args(args, draft, &values)?;
        payload.insert("args".to_owned(), Value::Object(edited));
        return Some((
            values,
            Value::Array(vec![
                items[0].clone(),
                items[1].clone(),
                Value::Object(payload),
            ]),
        ));
    }
    let catalog = items.len() >= 3
        && items.len() <= 4
        && items[0].as_str() == Some(CATALOG_APPROVAL_TOOL)
        && items[1]
            .as_str()
            .is_some_and(|tool| tool.ends_with("_execute_tool"))
        && items[2]
            .as_object()
            .is_some_and(|wrapper| wrapper.get("arguments").and_then(Value::as_object).is_some());
    if catalog {
        let mut wrapper = items[2].as_object()?.clone();
        let args = wrapper.get("arguments")?.as_object()?;
        let edited = edit_args(args, draft, &values)?;
        wrapper.insert("arguments".to_owned(), Value::Object(edited));
        let mut rebuilt = vec![items[0].clone(), items[1].clone(), Value::Object(wrapper)];
        rebuilt.extend(items.iter().skip(3).cloned());
        return Some((values, Value::Array(rebuilt)));
    }
    None
}

impl CardBranch for ApprovalAnswers {
    fn handles(&self, ask: &Value) -> bool {
        is_approval_ask(ask)
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        run: &'a WaitingRun,
        ask: &'a Value,
        input: &'a AnswerInput<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<BranchOutcome>, RunInputError>> + Send + 'a>>
    {
        Box::pin(async move {
            let instruction_update = ask.get("instructionUpdate").filter(|v| !v.is_null());
            let outgoing_draft = ask.get("outgoingDraft").filter(|v| !v.is_null());

            // An instruction card takes exactly
            // `{"instructions": "…"}` and records allow.
            let mut edited_instructions: Option<String> = None;
            let mut approval_answer = input.answer.clone();
            if instruction_update.is_some() && input.answer.starts_with('{') {
                let edited: Value = match serde_json::from_str(&input.answer) {
                    Ok(value) => value,
                    Err(_) => return Ok(None),
                };
                let Some(object) = edited.as_object() else {
                    return Ok(None);
                };
                if object.len() != 1 {
                    return Ok(None);
                }
                let Some(text) = object.get("instructions").and_then(Value::as_str) else {
                    return Ok(None);
                };
                if utf16_len(text) > BOT_INSTRUCTIONS_MAX_LENGTH {
                    return Ok(None);
                }
                edited_instructions = Some(text.to_owned());
                approval_answer = "allow".to_owned();
            }

            if outgoing_draft.is_some() && input.answer != "deny" {
                approval_answer = "allow".to_owned();
            }
            let any_site = ask.get("anySite").and_then(Value::as_bool) == Some(true);
            if approval_answer == ALLOW_ANY_SITE_ANSWER && any_site {
                approval_answer = "always".to_owned();
            }
            let offered = ask
                .get("actions")
                .and_then(Value::as_array)
                .is_some_and(|actions| {
                    actions
                        .iter()
                        .any(|action| text_field(action, "id") == Some(approval_answer.as_str()))
                });
            if !offered {
                return Ok(None);
            }

            let effect_id = match text_field(ask, "approvalEffectId") {
                Some(id) => id.to_owned(),
                None => return Ok(None),
            };
            let effect = sqlx::query(
                r#"SELECT kind, request, "batchActions" AS batch_actions
                   FROM external_effects
                   WHERE id = $1 AND "spaceId" = $2 AND "runId" = $3 AND status = 'intended'"#,
            )
            .bind(&effect_id)
            .bind(input.space_id)
            .bind(input.run_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(effect) = effect else {
                return Ok(None);
            };
            let effect_kind: String = effect.get("kind");
            let request: Value = effect.get("request");
            let batch_actions: Value = effect
                .get::<Option<Value>, _>("batch_actions")
                .unwrap_or(Value::Null);

            let (edited_request, edited_values) = if outgoing_draft.is_some()
                && approval_answer == "allow"
            {
                let draft: OutgoingDraft =
                    match serde_json::from_value(outgoing_draft.cloned().unwrap_or_default()) {
                        Ok(draft) => draft,
                        Err(_) => return Ok(None),
                    };
                match edit_outgoing_draft(&request, &draft, &input.answer) {
                    Some((values, edited)) => (Some(edited), Some(values)),
                    None => return Ok(None),
                }
            } else {
                (None, None)
            };

            if let Some(update) = instruction_update {
                let bot_matches = text_field(update, "botId") == Some(run.bot_id.as_str());
                if effect_kind != "update_bot"
                    || !bot_matches
                    || !matches!(approval_answer.as_str(), "allow" | "deny")
                    || run.user_id != input.answered_by
                {
                    return Ok(None);
                }
            }

            // Standing approval (raw answer decides).
            let mut standing: Option<Standing> = None;
            if input.answer == "always" || input.answer == ALLOW_ANY_SITE_ANSWER {
                if run.user_id != input.answered_by {
                    return Ok(None);
                }
                let site = standing_approval_site(&effect_kind, &request, &input.answer);
                let mut tools: Vec<BatchAction> = Vec::new();
                if site.is_none() && effect_kind != "web_fetch" {
                    // TS: stored actions, or the effect's
                    // own kind; an unparsable column (the
                    // JsonColumnMismatchError catch) skips
                    // the save entirely.
                    let (actions, usable) = if batch_actions.is_null() {
                        (vec![BatchAction::Name(effect_kind.clone())], true)
                    } else if let Some(stored) = stored_batch_actions(&batch_actions) {
                        (stored, true)
                    } else {
                        (Vec::new(), false)
                    };
                    if usable {
                        let allowed: Vec<BatchAction> = actions
                            .into_iter()
                            .filter(|tool| match tool {
                                BatchAction::Name(name) => tool_allows_standing_approval(name),
                                BatchAction::Scoped(_) => true,
                            })
                            .collect();
                        tools = current_batch_standing_approval(tx, allowed).await?;
                    }
                }
                if site.is_none() && tools.is_empty() {
                    // A legacy card can acknowledge one
                    // call; show what was approved.
                    approval_answer = "allow".to_owned();
                }
                standing = Some(match site {
                    Some(site) => Standing::Site(site),
                    None => Standing::Tools(tools),
                });
            }

            let state = ApprovalState {
                answer: approval_answer,
                effect_id,
                effect_kind,
                edited_instructions,
                edited_request,
                edited_values,
                standing,
            };
            Ok(Some(BranchOutcome {
                state: Some(Box::new(state)),
                ..BranchOutcome::default()
            }))
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        _run: &'a WaitingRun,
        ask: &'a Value,
        input: &'a AnswerInput<'a>,
        preliminary: BranchOutcome,
    ) -> Pin<Box<dyn Future<Output = Result<BranchOutcome, RunInputError>> + Send + 'a>>
    {
        Box::pin(async move {
            let state = match preliminary.state {
                Some(boxed) => *boxed.downcast::<ApprovalState>().expect("approval state"),
                None => return Ok(BranchOutcome::default()),
            };
            let recorded_answer = state.answer.clone();

            if let Some(edited) = &state.edited_instructions {
                let stored = sqlx::query("SELECT request FROM external_effects WHERE id = $1")
                    .bind(&state.effect_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let Some(stored) = stored else {
                    return Err(RunInputError::Conflict(
                        "This request was already answered.".to_owned(),
                    ));
                };
                let mut request = stored.get::<Value, _>("request");
                let Some(object) = request.as_object_mut() else {
                    return Err(RunInputError::Unreadable);
                };
                object.insert("instructions".to_owned(), Value::String(edited.clone()));
                let new_key = approval_effect_key(input.run_id, &state.effect_kind, &request)
                    .ok_or(RunInputError::Unreadable)?;
                sqlx::query(
                    r#"UPDATE external_effects
                       SET request = $1, "idempotencyKey" = $2 WHERE id = $3"#,
                )
                .bind(&request)
                .bind(&new_key)
                .bind(&state.effect_id)
                .execute(&mut *tx)
                .await?;
            }

            let decided = if matches!(state.answer.as_str(), "allow" | "always") {
                "approved"
            } else {
                "denied"
            };
            // TS `approvalEffectStatusSources(decided)`:
            // both decisions move only from `intended`.
            let sources = vec!["intended"];
            let answered = match (&state.edited_request, input.expired) {
                (Some(edited), true) => {
                    sqlx::query(
                        r#"UPDATE external_effects
                           SET status = $1, request = $2, result = $3
                           WHERE id = $4 AND status = ANY($5)"#,
                    )
                    .bind(decided)
                    .bind(edited)
                    .bind(expired_result())
                    .bind(&state.effect_id)
                    .bind(&sources)
                    .execute(&mut *tx)
                    .await?
                }
                (Some(edited), false) => {
                    sqlx::query(
                        r#"UPDATE external_effects
                           SET status = $1, request = $2
                           WHERE id = $3 AND status = ANY($4)"#,
                    )
                    .bind(decided)
                    .bind(edited)
                    .bind(&state.effect_id)
                    .bind(&sources)
                    .execute(&mut *tx)
                    .await?
                }
                (None, true) => {
                    sqlx::query(
                        r#"UPDATE external_effects
                           SET status = $1, result = $2
                           WHERE id = $3 AND status = ANY($4)"#,
                    )
                    .bind(decided)
                    .bind(expired_result())
                    .bind(&state.effect_id)
                    .bind(&sources)
                    .execute(&mut *tx)
                    .await?
                }
                (None, false) => {
                    sqlx::query(
                        r#"UPDATE external_effects SET status = $1
                           WHERE id = $2 AND status = ANY($3)"#,
                    )
                    .bind(decided)
                    .bind(&state.effect_id)
                    .bind(&sources)
                    .execute(&mut *tx)
                    .await?
                }
            };
            if answered.rows_affected() != 1 {
                return Err(RunInputError::Conflict(
                    "This request was already answered.".to_owned(),
                ));
            }

            if let Some(standing) = &state.standing {
                let scope = MemberScope {
                    user_id: &input.answered_by,
                    space_id: input.space_id,
                };
                match standing {
                    Standing::Site(site) => {
                        save_standing(tx, &scope, ActionApprovalMatchKind::Site, site).await?;
                    }
                    Standing::Tools(tools) => {
                        for tool in tools {
                            match tool {
                                BatchAction::Name(name) => {
                                    save_standing(
                                        tx,
                                        &scope,
                                        ActionApprovalMatchKind::Tool,
                                        name,
                                    )
                                    .await?;
                                }
                                BatchAction::Scoped(action) => {
                                    let value = connection_tool_rule_value(action);
                                    save_standing(
                                        tx,
                                        &scope,
                                        ActionApprovalMatchKind::ConnectionTool,
                                        &value,
                                    )
                                    .await?;
                                }
                            }
                        }
                    }
                }
            }

            let mut block_fields: Vec<(String, Value)> = Vec::new();
            if state.edited_values.is_some()
                && let Some(draft) = ask.get("outgoingDraft").filter(|v| !v.is_null())
                && let Some(object) = draft.as_object()
            {
                let mut replaced = object.clone();
                replaced.insert(
                    "values".to_owned(),
                    serde_json::to_value(state.edited_values.as_ref().expect("values"))
                        .expect("values serialize"),
                );
                block_fields.push(("outgoingDraft".to_owned(), Value::Object(replaced)));
            }
            if let Some(edited) = &state.edited_instructions
                && let Some(update) = ask.get("instructionUpdate").filter(|v| !v.is_null())
                && let Some(object) = update.as_object()
            {
                let mut replaced = object.clone();
                replaced.insert("after".to_owned(), Value::String(edited.clone()));
                block_fields.push(("instructionUpdate".to_owned(), Value::Object(replaced)));
                let before = text_field(update, "before").unwrap_or_default();
                block_fields.push((
                    "detail".to_owned(),
                    Value::String(instruction_update_diff(before, edited)),
                ));
            }

            let decision = if state.answer == "always" {
                input.answer.clone()
            } else {
                state.answer.clone()
            };
            Ok(BranchOutcome {
                recorded_answer,
                block_fields,
                audit: Some(AuditNote {
                    decision,
                    effect_kind: state.effect_kind.clone(),
                    effect_id: state.effect_id.clone(),
                }),
                state: None,
            })
        })
    }
}

/// End an approval card an unattended run posted if it
/// is still unanswered (TS `expireApprovalCard`): the
/// run resumed told nobody answered in time. Returns
/// whether the card was answered (the caller wakes
/// the run). The queue transition inside the answer
/// arbitrates against a simultaneous human answer.
pub async fn expire_approval_card(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    effect_id: &str,
) -> Result<bool, RunInputError> {
    let run = sqlx::query(
        r#"SELECT status, "spaceId" AS space_id, "userId" AS user_id
           FROM runs WHERE id = $1"#,
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let Some(run) = run else {
        return Ok(false);
    };
    if run.get::<String, _>("status") != "waiting_input" {
        return Ok(false);
    }
    let space_id: String = run.get("space_id");
    let user_id: String = run.get("user_id");
    let messages = sqlx::query(
        r#"SELECT id, "threadId" AS thread_id, blocks FROM messages
           WHERE "runId" = $1 AND role = 'bot'
           ORDER BY "createdAt" DESC, seq DESC LIMIT 5"#,
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    let mut card: Option<(String, String)> = None;
    for message in &messages {
        let message_id: String = message.get("id");
        let thread_id: String = message.get("thread_id");
        let stored: Value = message.get("blocks");
        let entries = open_stored_blocks(ring, &space_id, &thread_id, &message_id, &stored);
        let found = entries.iter().any(|block| {
            block.get("kind").and_then(Value::as_str) == Some("ask")
                && block.get("approvalEffectId").and_then(Value::as_str) == Some(effect_id)
                && block.get("status").and_then(Value::as_str) != Some("answered")
        });
        if found {
            card = Some((message_id, thread_id));
            break;
        }
    }
    let Some((message_id, thread_id)) = card else {
        return Ok(false);
    };
    let branch = ApprovalAnswers;
    let branches: [&dyn CardBranch; 1] = [&branch];
    let answered = answer_run_input(
        pool,
        ring,
        &branches,
        &AnswerInput {
            answer_message_id: None,
            space_id: &space_id,
            thread_id: &thread_id,
            run_id,
            message_id: &message_id,
            answered_by: user_id,
            answer: "deny".to_owned(),
            client_nonce: None,
            login_fields: None,
            username: None,
            remember: None,
            dismiss: false,
            expired: true,
        },
    )
    .await?;
    Ok(answered.is_some())
}
