//! Typed-message answers (TOOL-11 step 6): T11-15 a
//! composer message answers a waiting question; T11-16
//! a message that starts the person's next turn instead
//! retires the open question and cancels its run. Never
//! for secret or approval cards. TS sources:
//! `packages/db/src/threads/thread-ask.ts`
//! (`eligibleWaitingTextAnswer`,
//! `answerWaitingRunWithTextInTransaction`,
//! `retireWaitingQuestionInTransaction`); caller in
//! `apps/api/src/threads/thread-target.ts` (send).
//!
//! Deviations: run-secret rows have no Rust store yet,
//! so the retire step's secret deletion is omitted; the
//! answered-run steering rows for attachment sends stay
//! with the send path's steering seam.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_rpc::MESSAGE_REACTIONS;

use super::RunInputError;
use super::answer::{AnswerInput, answer_in, open_stored_blocks};
use super::ask_block::{find_pending_ask, is_text_answerable_ask};
use crate::run_history::{RunWrite, append_event_in};

/// TS `PENDING_ASK_SCAN`.
const PENDING_ASK_SCAN: i64 = 50;

/// TS `ACTIVE_RUN_STATUSES` (task cancel guard).
const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// Inputs for [`handle_text_send_in`]. The caller has
/// already stored the user message in this transaction
/// and holds the thread lock.
pub struct TextSendInput<'a> {
    pub space_id: &'a str,
    pub thread_id: &'a str,
    /// The bot the send targets; `None` in a group chat.
    pub bot_id: Option<&'a str>,
    pub answered_by: &'a str,
    /// The resolved composer text, untrimmed.
    pub answer: &'a str,
    /// The stored user message's id.
    pub answer_message_id: &'a str,
    /// The stored message's seq; eligibility sees only
    /// earlier rows.
    pub before_message_seq: i32,
    pub reply_to_message_id: Option<&'a str>,
}

/// The first run a typed message answered.
#[derive(Debug, Clone)]
pub struct AnsweredRun {
    pub run_id: String,
    pub task_id: String,
}

/// What the hook did inside the send transaction.
#[derive(Debug, Default)]
pub struct TextSendOutcome {
    pub answered: Option<AnsweredRun>,
    pub retired: Vec<String>,
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
        None => false,
    }
}

fn text_field<'a>(block: &'a Value, key: &str) -> Option<&'a str> {
    block.get(key).and_then(Value::as_str)
}

fn load_entries(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Vec<Value> {
    open_stored_blocks(ring, space_id, thread_id, message_id, stored)
}

/// TS `findTextAnswerableAsk`: the first pending ask in
/// the run's newest bot messages, when it is a question.
async fn find_text_answerable_ask(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<(String, Value)>, RunInputError> {
    let rows = sqlx::query(
        r#"SELECT id, blocks FROM messages
           WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot'
           ORDER BY seq DESC LIMIT $3"#,
    )
    .bind(thread_id)
    .bind(run_id)
    .bind(PENDING_ASK_SCAN)
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let entries = load_entries(ring, space_id, thread_id, &message_id, &stored);
        if let Some(pending) = find_pending_ask(&entries) {
            return Ok(is_text_answerable_ask(&pending.ask).then_some((message_id, pending.ask)));
        }
    }
    Ok(None)
}

/// TS `messageReaction` over stored rows.
fn is_reaction(role: &str, reply_to: Option<&str>, reply_quotes: &Value, blocks: &[Value]) -> bool {
    if role != "user" || reply_to.is_none() || blocks.len() != 1 {
        return false;
    }
    let quotes_present = match reply_quotes {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        _ => true,
    };
    if quotes_present {
        return false;
    }
    let block = &blocks[0];
    text_field(block, "kind") == Some("text")
        && text_field(block, "text").is_some_and(|text| MESSAGE_REACTIONS.contains(&text))
}

/// TS `waitsOnAnotherMember`.
async fn waits_on_another_member(
    tx: &mut PgConnection,
    space_id: &str,
    answered_by: &str,
    role: &str,
    run_id: Option<&str>,
    blocks: &[Value],
) -> Result<bool, RunInputError> {
    if role != "bot" {
        return Ok(false);
    }
    let Some(run_id) = run_id else {
        return Ok(false);
    };
    let all_questions = blocks
        .iter()
        .all(|block| text_field(block, "kind") == Some("ask") && is_text_answerable_ask(block));
    let any_open = blocks.iter().any(|block| {
        text_field(block, "kind") == Some("ask") && text_field(block, "status") != Some("answered")
    });
    if !all_questions || !any_open {
        return Ok(false);
    }
    let row = sqlx::query(r#"SELECT "userId", status FROM runs WHERE id = $1 AND "spaceId" = $2"#)
        .bind(run_id)
        .bind(space_id)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(row.is_some_and(|row| {
        row.get::<String, _>("status") == "waiting_input"
            && row.get::<String, _>("userId") != answered_by
    }))
}

/// TS `eligibleWaitingTextAnswer` (send path: no strict
/// message target). Returns the card's message id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn eligible_text_answer(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    run_id: &str,
    answered_by: &str,
    answer_trimmed: &str,
    before_message_seq: i32,
    reply_to_message_id: Option<&str>,
) -> Result<Option<String>, RunInputError> {
    if answer_trimmed.is_empty() {
        return Ok(None);
    }
    let Some((card_message_id, _ask)) =
        find_text_answerable_ask(tx, ring, space_id, thread_id, run_id).await?
    else {
        return Ok(None);
    };
    if reply_to_message_id == Some(card_message_id.as_str()) {
        return Ok(Some(card_message_id));
    }
    // Reactions are projected beneath their target, not
    // new transcript messages, and an unquoted message
    // also passes over newer questions waiting on other
    // members.
    let mut before_seq = before_message_seq;
    loop {
        let row = sqlx::query(
            r#"SELECT id, seq, role, "runId", blocks, "replyToMessageId", "replyQuotes"
               FROM messages WHERE "threadId" = $1 AND seq < $2
               ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(thread_id)
        .bind(before_seq)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let latest_id: String = row.try_get("id")?;
        if latest_id == card_message_id {
            return Ok(Some(card_message_id));
        }
        let seq: i32 = row.try_get("seq")?;
        let role: String = row.try_get("role")?;
        let latest_run: Option<String> = row.try_get("runId")?;
        let latest_reply_to: Option<String> = row.try_get("replyToMessageId")?;
        let stored: Value = row.try_get("blocks")?;
        let reply_quotes: Value = row
            .try_get::<Option<Value>, _>("replyQuotes")?
            .unwrap_or(Value::Null);
        let blocks = load_entries(ring, space_id, thread_id, &latest_id, &stored);
        let passed_over = is_reaction(&role, latest_reply_to.as_deref(), &reply_quotes, &blocks)
            || (reply_to_message_id.is_none()
                && waits_on_another_member(
                    tx,
                    space_id,
                    answered_by,
                    &role,
                    latest_run.as_deref(),
                    &blocks,
                )
                .await?);
        if !passed_over {
            return Ok(None);
        }
        before_seq = seq;
    }
}

/// Append one event for the run being retired.
#[allow(clippy::too_many_arguments)]
async fn append_retire_event(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    run_id: &str,
    kind: &str,
    payload: &Value,
) -> Result<(), RunInputError> {
    append_event_in(
        tx,
        ring,
        &RunWrite {
            run_id,
            space_id,
            thread_id,
            bot_id,
            lease: None,
        },
        kind,
        payload,
    )
    .await?;
    Ok(())
}

/// TS `retireWaitingQuestionInTransaction`: close the
/// open questions with this answer and cancel the run.
/// The caller holds the thread lock. Never for a secret
/// or approval card. `Ok(false)` changed nothing.
#[allow(clippy::too_many_arguments)]
pub async fn retire_waiting_question_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    bot_id: Option<&str>,
    run_id: &str,
    answer: &str,
    answer_message_id: &str,
) -> Result<bool, RunInputError> {
    let answer = answer.trim();
    if answer.is_empty() {
        return Ok(false);
    }
    let run_row = sqlx::query(
        r#"SELECT "taskId", "userId", "botId" FROM runs
           WHERE id = $1 AND "spaceId" = $2 AND "threadId" = $3
             AND status = 'waiting_input'
             AND ($4::text IS NULL OR "botId" = $4)"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(thread_id)
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(run_row) = run_row else {
        return Ok(false);
    };
    let task_id: String = run_row.try_get("taskId")?;
    let run_bot_id: String = run_row.try_get("botId")?;
    let messages = sqlx::query(
        r#"SELECT id, blocks FROM messages
           WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot'
           ORDER BY seq ASC"#,
    )
    .bind(thread_id)
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await?;
    // Collect edits first: a secret/approval pending
    // block anywhere refuses the whole retire.
    let mut questions: Vec<(String, Vec<Value>)> = Vec::new();
    for row in &messages {
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let entries = load_entries(ring, space_id, thread_id, &message_id, &stored);
        let pending: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, block)| {
                text_field(block, "kind") == Some("ask")
                    && text_field(block, "status") != Some("answered")
            })
            .map(|(index, _)| index)
            .collect();
        if pending.iter().any(|&index| {
            text_field(&entries[index], "input") == Some("secret")
                || truthy(entries[index].get("approvalEffectId"))
        }) {
            return Ok(false);
        }
        if pending.is_empty() {
            continue;
        }
        let mut edited = entries;
        for index in pending {
            if let Some(object) = edited[index].as_object_mut() {
                object.insert("status".to_owned(), json!("answered"));
                object.insert("answer".to_owned(), json!(answer));
                object.insert("answerMessageId".to_owned(), json!(answer_message_id));
            }
        }
        questions.push((message_id, edited));
    }
    if questions.is_empty() {
        return Ok(false);
    }
    // Message edits and their events land while the run
    // still waits (the event writer refuses cancelled
    // runs; TS appends them with allowCancelledRun after
    // the cancel in the same transaction).
    for (message_id, edited) in &questions {
        let edited_value = Value::Array(edited.clone());
        let sealed_text =
            crate::run_history::seal_blocks(ring, space_id, thread_id, message_id, &edited_value);
        let sealed_blocks: Value =
            serde_json::from_str(&sealed_text).unwrap_or_else(|_| edited_value.clone());
        sqlx::query("UPDATE messages SET blocks = $1 WHERE id = $2")
            .bind(&sealed_blocks)
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
        append_retire_event(
            tx,
            ring,
            space_id,
            thread_id,
            &run_bot_id,
            run_id,
            "thread.message.updated",
            &json!({"messageId": message_id, "role": "bot", "blocks": edited_value}),
        )
        .await?;
    }
    let cancelled = sqlx::query(
        r#"UPDATE runs SET status = 'cancelled', "completedAt" = clock_timestamp(),
             checkpoint = NULL, "leaseOwner" = NULL, "leaseExpiresAt" = NULL
           WHERE id = $1 AND "spaceId" = $2 AND "threadId" = $3 AND "botId" = $4
             AND status = 'waiting_input'"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(thread_id)
    .bind(&run_bot_id)
    .execute(&mut *tx)
    .await?;
    if cancelled.rows_affected() != 1 {
        return Ok(false);
    }
    // MSG-7 R20: the typed-answer retirement is a cancellation
    // transition; its reply job is due now, in this transaction.
    crate::run_cancellation::schedule_reply_job(tx, run_id, "cancelled").await?;
    sqlx::query(
        r#"DELETE FROM external_effects
           WHERE "runId" = $1 AND kind = 'runtime_checkpoint' AND status = 'runtime_checkpoint'"#,
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE attempts SET status = 'cancelled', "finishedAt" = clock_timestamp()
           WHERE "runId" = $1 AND status = 'waiting_input'"#,
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE tasks SET status = 'cancelled'
           WHERE id = $1 AND NOT EXISTS (
             SELECT 1 FROM runs WHERE "taskId" = $1 AND status = ANY($2))"#,
    )
    .bind(&task_id)
    .bind(ACTIVE_RUN_STATUSES)
    .execute(&mut *tx)
    .await?;
    append_retire_event(
        tx,
        ring,
        space_id,
        thread_id,
        &run_bot_id,
        run_id,
        "run.cancelled",
        &json!({}),
    )
    .await?;
    Ok(true)
}

/// The send-transaction hook (T11-15/T11-16): for each
/// of the sender's waiting runs in the thread, answer
/// it from the typed text when eligible, else retire
/// its question. A quoted card targets only its run.
pub async fn handle_text_send_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    input: &TextSendInput<'_>,
) -> Result<TextSendOutcome, RunInputError> {
    let mut outcome = TextSendOutcome::default();
    let answer_trimmed = input.answer.trim();
    if answer_trimmed.is_empty() {
        return Ok(outcome);
    }
    let targeted_run: Option<String> = match input.reply_to_message_id {
        Some(reply_to) => {
            sqlx::query_scalar(r#"SELECT "runId" FROM messages WHERE id = $1 AND "threadId" = $2"#)
                .bind(reply_to)
                .bind(input.thread_id)
                .fetch_optional(&mut *tx)
                .await?
        }
        None => None,
    };
    let waiting = sqlx::query(
        r#"SELECT id, "taskId" FROM runs
           WHERE "threadId" = $1 AND "spaceId" = $2 AND status = 'waiting_input'
             AND "userId" = $3
             AND ($4::text IS NULL OR "botId" = $4)
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(input.thread_id)
    .bind(input.space_id)
    .bind(input.answered_by)
    .bind(input.bot_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in waiting {
        let run_id: String = row.try_get("id")?;
        let task_id: String = row.try_get("taskId")?;
        if let Some(target) = &targeted_run
            && target != &run_id
        {
            continue;
        }
        let eligible = eligible_text_answer(
            tx,
            ring,
            input.space_id,
            input.thread_id,
            &run_id,
            input.answered_by,
            answer_trimmed,
            input.before_message_seq,
            input.reply_to_message_id,
        )
        .await?;
        match eligible {
            Some(card_message_id) => {
                let answered = answer_in(
                    tx,
                    ring,
                    &[],
                    &AnswerInput {
                        answer_message_id: Some(input.answer_message_id),
                        space_id: input.space_id,
                        thread_id: input.thread_id,
                        run_id: &run_id,
                        message_id: &card_message_id,
                        answered_by: input.answered_by.to_owned(),
                        answer: answer_trimmed.to_owned(),
                        client_nonce: None,
                        login_fields: None,
                        username: None,
                        remember: None,
                        dismiss: false,
                        expired: false,
                    },
                )
                .await?;
                if answered.is_some() && outcome.answered.is_none() {
                    outcome.answered = Some(AnsweredRun { run_id, task_id });
                }
            }
            None => {
                if retire_waiting_question_in(
                    tx,
                    ring,
                    input.space_id,
                    input.thread_id,
                    input.bot_id,
                    &run_id,
                    answer_trimmed,
                    input.answer_message_id,
                )
                .await?
                {
                    outcome.retired.push(run_id);
                }
            }
        }
    }
    Ok(outcome)
}
