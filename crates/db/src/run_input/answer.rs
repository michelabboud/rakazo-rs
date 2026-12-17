//! Answering a waiting run's card (TOOL-11 steps 3,
//! T11-6..T11-14): TS `commitAnswerRunInput` /
//! `answerRunInput` in `thread-ask.ts`, question branch
//! only. Approval and secret cards have no branch until
//! TOOL-5/CON land theirs; an answer to such a card is
//! "not awaiting" (`Ok(None)`, the API's 409).
//!
//! Order mirrors TS: thread lock, run, message, branch
//! validation, then the `waiting_input → queued`
//! transition as the deciding write, spoken-answer
//! utterance, branch body (task prompt), block edit,
//! update event. The caller notifies, publishes the
//! runs change, and wakes the run after commit (T11-14).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rakazo_auth::content_crypto::{ContentLocation, ciphertext_key_id, open_text, seal_text};
use rakazo_auth::content_rows::{ContentKeyRing, open_json_located};
use rakazo_contracts::bots_secrets::LoginFieldInput;
use rakazo_core::runs::run_state::is_conversational_run;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use super::ask_block::{
    AnswerEdit, apply_answer_edit, find_pending_ask, is_approval_ask, is_secret_ask,
    resolve_ask_choice, resume_choice_label,
};
use super::{RunInputError, ThreadNotice};
use crate::run_history::{NewMessage, Role, RunWrite, add_message_in, append_event_in};
use crate::run_turns::retire_in;

/// An answer being committed (TS `AnswerRunInput`).
#[derive(Clone, Debug)]
pub struct AnswerInput<'a> {
    /// A composer message already accepted in this
    /// transaction, never client-supplied.
    pub answer_message_id: Option<&'a str>,
    pub space_id: &'a str,
    pub thread_id: &'a str,
    pub run_id: &'a str,
    pub message_id: &'a str,
    pub answered_by: String,
    pub answer: String,
    pub client_nonce: Option<&'a str>,
    pub login_fields: Option<Vec<LoginFieldInput>>,
    pub username: Option<String>,
    pub remember: Option<bool>,
    pub dismiss: bool,
    pub expired: bool,
}

/// The committed answer's after-commit facts.
#[derive(Clone, Debug)]
pub struct Answered {
    pub thread_id: String,
    pub seq: i32,
    pub run_id: String,
    /// Branch audit note (approval decisions; TOOL-5).
    pub audit: Option<AuditNote>,
}

/// An approval decision's audit facts (TS returns these
/// for the security event).
#[derive(Clone, Debug, PartialEq)]
pub struct AuditNote {
    pub decision: String,
    pub effect_kind: String,
    pub effect_id: String,
}

/// The waiting run row the commit reads.
#[derive(Clone, Debug)]
pub struct WaitingRun {
    pub bot_id: String,
    pub user_id: String,
    pub checkpoint: Option<String>,
    pub trigger: String,
    pub client_nonce: Option<String>,
    pub task_id: String,
}

/// What a branch body decided (recorded answer text,
/// extra stored block fields, audit note). `state`
/// carries a branch's validate-computed facts to its
/// commit (same transaction, after the queue claim).
#[derive(Default)]
pub struct BranchOutcome {
    pub recorded_answer: String,
    pub block_fields: Vec<(String, Value)>,
    pub audit: Option<AuditNote>,
    pub state: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for BranchOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BranchOutcome")
            .field("recorded_answer", &self.recorded_answer)
            .field("block_fields", &self.block_fields)
            .field("audit", &self.audit)
            .finish_non_exhaustive()
    }
}

/// A card branch (approval in TOOL-5, secret in CON).
/// `validate` runs before the queue transition (return
/// `Ok(None)` for "not awaiting"); `commit` runs after
/// it, at the branch-body point.
pub trait CardBranch: Send + Sync {
    fn handles(&self, ask: &Value) -> bool;
    fn validate<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        run: &'a WaitingRun,
        ask: &'a Value,
        input: &'a AnswerInput<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<BranchOutcome>, RunInputError>> + Send + 'a>> {
        let _ = (tx, run, ask, input);
        Box::pin(async { Ok(Some(BranchOutcome::default())) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        run: &'a WaitingRun,
        ask: &'a Value,
        input: &'a AnswerInput<'a>,
        preliminary: BranchOutcome,
    ) -> Pin<Box<dyn Future<Output = Result<BranchOutcome, RunInputError>> + Send + 'a>>;
}

/// The committed answer, for after-commit notification.
pub type AnswerNotice = ThreadNotice;

const STRATEGIC_INITIATIVE_NONCE_PREFIX: &str = "strategic-initiative";

fn resume_prompt(trigger: &str, task_prompt: &str, question: &str, answer: &str) -> String {
    if is_conversational_run(Some(trigger)) {
        return answer.to_owned();
    }
    let mut parts: Vec<&str> = Vec::new();
    let prompt = task_prompt.trim();
    if !prompt.is_empty() {
        parts.push(prompt);
    }
    let qa = format!("{}\nAnswer: {answer}", question.trim());
    parts.push(qa.as_str());
    parts.join("\n\n")
}

pub(super) fn open_stored_blocks(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Vec<Value> {
    let opened = match ring {
        Some(ring) => match open_json_located(
            ring,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            space_id,
            stored,
        ) {
            Ok(opened) => opened,
            Err(_) => return Vec::new(),
        },
        None => stored.clone(),
    };
    opened.as_array().cloned().unwrap_or_default()
}

fn open_task_prompt(
    ring: Option<&Arc<ContentKeyRing>>,
    task_id: &str,
    thread_id: &str,
    stored: &str,
) -> Result<String, RunInputError> {
    let Some(key_id) = ciphertext_key_id(stored) else {
        return Ok(stored.to_owned());
    };
    let Some(ring) = ring else {
        return Err(RunInputError::Unreadable);
    };
    let Some(key) = ring.key_by_id(key_id) else {
        return Err(RunInputError::Unreadable);
    };
    open_text(
        &key,
        &ContentLocation {
            table: "tasks".to_owned(),
            column: "prompt".to_owned(),
            row_id: task_id.to_owned(),
            owner: thread_id.to_owned(),
        },
        stored,
    )
    .map_err(|_| RunInputError::Unreadable)
}

fn seal_task_prompt(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    task_id: &str,
    thread_id: &str,
    prompt: &str,
) -> String {
    match ring.and_then(|ring| ring.current_for_space(space_id)) {
        Some(key) => seal_text(
            &key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    }
}

/// Commit an answer inside the caller's transaction.
/// `Ok(None)` is "not awaiting this answer".
pub async fn answer_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    branches: &[&dyn CardBranch],
    input: &AnswerInput<'_>,
) -> Result<Option<Answered>, RunInputError> {
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(input.thread_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        return Ok(None);
    }
    let run_row = sqlx::query(
        r#"SELECT r."botId" AS bot_id, r."userId" AS user_id, r.checkpoint,
                  r.trigger, r."clientNonce" AS client_nonce, r."taskId" AS task_id
           FROM runs r
           WHERE r.id = $1 AND r."spaceId" = $2 AND r.status = 'waiting_input'
             AND (r."threadId" = $3 OR (r.trigger = 'helper' AND EXISTS (
               SELECT 1 FROM messages m JOIN threads t ON t.id = m."threadId"
               WHERE m.id = r."sourceMessageId" AND m."threadId" = $3 AND t."spaceId" = $2)))"#,
    )
    .bind(input.run_id)
    .bind(input.space_id)
    .bind(input.thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(run_row) = run_row else {
        return Ok(None);
    };
    let run = WaitingRun {
        bot_id: run_row.get("bot_id"),
        user_id: run_row.get("user_id"),
        checkpoint: run_row.get("checkpoint"),
        trigger: run_row.get("trigger"),
        client_nonce: run_row.get("client_nonce"),
        task_id: run_row.get("task_id"),
    };
    if run.user_id != input.answered_by {
        return Ok(None);
    }
    let message_row = sqlx::query(
        r#"SELECT blocks FROM messages
           WHERE id = $1 AND "threadId" = $2 AND "runId" = $3 AND role = 'bot'"#,
    )
    .bind(input.message_id)
    .bind(input.thread_id)
    .bind(input.run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(message_row) = message_row else {
        return Ok(None);
    };
    let stored_blocks: Value = message_row.get("blocks");
    let mut entries = open_stored_blocks(
        ring,
        input.space_id,
        input.thread_id,
        input.message_id,
        &stored_blocks,
    );
    let Some(pending) = find_pending_ask(&entries) else {
        return Ok(None);
    };
    let ask = pending.ask.clone();
    let approval_ask = is_approval_ask(&ask);
    let secret_ask = is_secret_ask(&ask);
    let actions: Vec<Value> = ask
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let choice_ask = !approval_ask && !secret_ask && !actions.is_empty();
    let selected_choice = if choice_ask {
        resolve_ask_choice(&input.answer, &actions)
    } else {
        None
    };
    // Branch-independent validity (TS order).
    if input.dismiss && (!secret_ask || !input.answer.is_empty()) {
        return Ok(None);
    }
    if input.expired && (!approval_ask || input.answer != "deny") {
        return Ok(None);
    }
    if !secret_ask && (input.username.is_some() || input.login_fields.is_some()) {
        return Ok(None);
    }
    if input.remember.is_some() && !secret_ask {
        return Ok(None);
    }

    let mut branch: Option<&dyn CardBranch> = None;
    let mut preliminary = BranchOutcome::default();
    if approval_ask || secret_ask {
        let Some(found) = branches.iter().find(|candidate| candidate.handles(&ask)) else {
            return Ok(None);
        };
        match found.validate(&mut *tx, &run, &ask, input).await? {
            Some(outcome) => {
                preliminary = outcome;
                branch = Some(*found);
            }
            None => return Ok(None),
        }
    }

    let answers_opener = run.trigger == "created"
        || (run.trigger == "routine"
            && run
                .client_nonce
                .as_deref()
                .is_some_and(|nonce| nonce.starts_with(&format!("{STRATEGIC_INITIATIVE_NONCE_PREFIX}:"))));
    let resumed_trigger: &str = if answers_opener && !approval_ask && !secret_ask {
        "user"
    } else {
        &run.trigger
    };
    let queued = sqlx::query(
        r#"UPDATE runs SET status = 'queued',
             trigger = CASE WHEN $4 THEN $5 ELSE trigger END,
             "sourceMessageId" = CASE WHEN $6 THEN $7 ELSE "sourceMessageId" END,
             checkpoint = CASE WHEN $8 THEN NULL ELSE checkpoint END
           WHERE id = $1 AND "spaceId" = $2 AND status = 'waiting_input'
             AND ("threadId" = $3 OR (trigger = 'helper' AND EXISTS (
               SELECT 1 FROM messages m JOIN threads t ON t.id = m."threadId"
               WHERE m.id = runs."sourceMessageId" AND m."threadId" = $3 AND t."spaceId" = $2)))"#,
    )
    .bind(input.run_id)
    .bind(input.space_id)
    .bind(input.thread_id)
    .bind(resumed_trigger != run.trigger)
    .bind(resumed_trigger)
    .bind(resumed_trigger != run.trigger && input.answer_message_id.is_some())
    .bind(input.answer_message_id)
    .bind(choice_ask)
    .execute(&mut *tx)
    .await?;
    if queued.rows_affected() != 1 {
        return Ok(None);
    }
    sqlx::query(
        r#"UPDATE rakazo_runs SET status = 'queued', updated_at = now()
           WHERE run_id = $1 AND status = 'waiting_input'"#,
    )
    .bind(input.run_id)
    .execute(&mut *tx)
    .await?;
    if run.trigger == "created" && resumed_trigger == "user" {
        retire_in(&mut *tx, input.run_id, input.space_id).await?;
    }

    // A spoken answer (nonce carries the call id) is also
    // a durable user utterance; never for a secret card.
    let call_id = rakazo_core::bot_export::call_id_from_client_nonce(input.client_nonce);
    if call_id.is_some() && !secret_ask {
        let write = RunWrite {
            run_id: input.run_id,
            space_id: input.space_id,
            thread_id: input.thread_id,
            bot_id: &run.bot_id,
            lease: None,
        };
        let utterance = NewMessage {
            role: Role::User,
            blocks: vec![json!({"kind": "text", "text": input.answer})],
            tool_history: None,
            mark_unread: Some(false),
            client_nonce: input.client_nonce.map(str::to_owned),
        };
        add_message_in(&mut *tx, ring, &write, &utterance).await?;
    }

    let outcome: BranchOutcome = if let Some(branch) = branch {
        branch.commit(&mut *tx, &run, &ask, input, preliminary).await?
    } else {
        // Question branch body: the task prompt becomes
        // the answer (T11-11).
        let resume_label = selected_choice.as_ref().map(|(id, label)| {
            let checkpoint_label = resume_choice_label(run.checkpoint.as_deref(), id, label);
            format!("Selected choice {id}: {checkpoint_label}")
        });
        let answer_text = resume_label.unwrap_or_else(|| input.answer.clone());
        let task_row = sqlx::query(
            r#"SELECT prompt, "threadId" AS thread_id FROM tasks WHERE id = $1"#,
        )
        .bind(&run.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(task_row) = task_row {
            let stored_prompt: String = task_row.get("prompt");
            let task_thread: String = task_row.get("thread_id");
            let current = open_task_prompt(ring, &run.task_id, &task_thread, &stored_prompt)?;
            let question = ask.get("text").and_then(Value::as_str).unwrap_or("");
            let next = resume_prompt(resumed_trigger, &current, question, &answer_text);
            let sealed = seal_task_prompt(
                ring,
                input.space_id,
                &run.task_id,
                &task_thread,
                &next,
            );
            sqlx::query(r#"UPDATE tasks SET prompt = $1 WHERE id = $2"#)
                .bind(&sealed)
                .bind(&run.task_id)
                .execute(&mut *tx)
                .await?;
        }
        BranchOutcome {
            recorded_answer: selected_choice
                .as_ref()
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| input.answer.clone()),
            block_fields: Vec::new(),
            audit: None,
            state: None,
        }
    };

    let entry = &mut entries[pending.entry_index];
    apply_answer_edit(
        entry,
        &AnswerEdit {
            answer: &outcome.recorded_answer,
            answer_message_id: if secret_ask {
                None
            } else {
                input.answer_message_id
            },
            dismissed: input.dismiss,
            expired: input.expired,
            remembered_false: input.remember == Some(false),
        },
    );
    if let Some(object) = entry.as_object_mut() {
        for (key, value) in &outcome.block_fields {
            object.insert(key.clone(), value.clone());
        }
    }
    let edited = Value::Array(entries.clone());
    let sealed_text = crate::run_history::seal_blocks(
        ring,
        input.space_id,
        input.thread_id,
        input.message_id,
        &edited,
    );
    let sealed_blocks: Value =
        serde_json::from_str(&sealed_text).unwrap_or_else(|_| edited.clone());
    sqlx::query("UPDATE messages SET blocks = $1 WHERE id = $2")
        .bind(&sealed_blocks)
        .bind(input.message_id)
        .execute(&mut *tx)
        .await?;
    let shown = crate::chat_blocks::stored_blocks(&edited);
    let event = append_event_in(
        &mut *tx,
        ring,
        &RunWrite {
            run_id: input.run_id,
            space_id: input.space_id,
            thread_id: input.thread_id,
            bot_id: &run.bot_id,
            lease: None,
        },
        "thread.message.updated",
        &json!({
            "messageId": input.message_id,
            "role": "bot",
            "blocks": shown,
        }),
    )
    .await?;
    Ok(Some(Answered {
        thread_id: input.thread_id.to_owned(),
        seq: event.seq,
        run_id: input.run_id.to_owned(),
        audit: outcome.audit,
    }))
}

/// Commit an answer in its own transaction (TS
/// `answerRunInput` minus realtime; the caller notifies
/// and wakes from the returned facts, T11-14).
pub async fn answer_run_input(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    branches: &[&dyn CardBranch],
    input: &AnswerInput<'_>,
) -> Result<Option<Answered>, RunInputError> {
    let mut tx = crate::system_tx::begin(
        pool,
        "answer a waiting run",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    let answered = answer_in(&mut tx, ring, branches, input).await?;
    if answered.is_some() {
        tx.commit().await?;
    }
    Ok(answered)
}
