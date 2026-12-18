//! Returning a delegated answer to the asking bot
//! (TOOL-22): TS `packages/adapters/src/messaging/
//! bot-messages.ts` (`returnBotMessageOutcome`,
//! `returnDelegatedReplyQuietly`, `reportBotMessageWait`,
//! `peerUpdateEndsQuietly`) and the reconciler's outcome
//! pass (`job-reconciler.ts`), over the MSG-27 delivery.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_core::bot_messages::{
    BOT_MESSAGE_MAX_LENGTH, bot_message_failure_after_result, bot_message_waiting_text,
    clamp_bot_message, is_quiet_peer_request, utf16_len,
};
use rakazo_db::bot_messages::{
    BotMessagesError, BotRunRef, BotSender, MessageBotInput, ReturnFrom,
    load_bot_message_context, message_bot, run_turned_to_user,
};
use rakazo_db::bot_outcomes::{
    already_returned_bot_message, bot_run_outcome_text, mark_bot_outcome_returned,
    outcome_intent, pending_bot_outcomes, requester_bot_id, touch_run_updated_at,
};
use sqlx::{PgPool, Row};

/// How a quiet delegated return ended (TS return values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuietReturn {
    Sent,
    Skipped,
    Undelivered,
}

type Lease<'a> = Option<(&'a str, i32)>;

/// Load a run's delivery identity (TS `run` + `bot` reads).
async fn load_run_sender(
    pool: &PgPool,
    run_id: &str,
) -> Result<Option<(BotRunRef, BotSender, String)>, BotMessagesError> {
    let row = sqlx::query(
        r#"SELECT r."spaceId", r."threadId", r."botId", r."userId",
                  r."sourceMessageId", r.trigger, b.name AS bot_name
           FROM runs r JOIN bots b ON b.id = r."botId" WHERE r.id = $1"#,
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let bot_id: String = row.try_get("botId")?;
    Ok(Some((
        BotRunRef {
            id: run_id.to_owned(),
            space_id: row.try_get("spaceId")?,
            thread_id: row.try_get("threadId")?,
            bot_id: bot_id.clone(),
            user_id: row.try_get("userId")?,
            source_message_id: row.try_get("sourceMessageId")?,
        },
        BotSender {
            id: bot_id,
            name: row.try_get("bot_name")?,
        },
        row.try_get("trigger")?,
    )))
}

/// TS `returnBotMessageOutcome`: send the outcome once,
/// notice a failure after an earlier result, then mark it.
#[allow(clippy::too_many_arguments)]
pub async fn return_bot_message_outcome(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    text: &str,
    intent: BotMessageIntent,
    force_unread: bool,
    failed: bool,
    lease: Lease<'_>,
) -> Result<bool, BotMessagesError> {
    let Some(requester) = requester_bot_id(pool, ring, run).await? else {
        mark_bot_outcome_returned(pool, &run.id).await?;
        return Ok(true);
    };
    if already_returned_bot_message(pool, ring, run, &requester).await? {
        if failed {
            let notice = message_bot(
                pool,
                ring,
                run,
                sender,
                &MessageBotInput {
                    bot_id: Some(requester.clone()),
                    message: clamp_bot_message(&bot_message_failure_after_result(text)),
                    intent: Some(BotMessageIntent::Status),
                    delivery_key: Some(format!("auto-outcome-after-result:{}", run.id)),
                    ..Default::default()
                },
                Some(ReturnFrom::Ended),
                force_unread,
                lease,
            )
            .await?;
            if notice.ok {
                mark_bot_outcome_returned(pool, &run.id).await?;
            }
            return Ok(notice.ok);
        }
        mark_bot_outcome_returned(pool, &run.id).await?;
        return Ok(true);
    }
    let sent = message_bot(
        pool,
        ring,
        run,
        sender,
        &MessageBotInput {
            bot_id: Some(requester),
            message: text.to_owned(),
            intent: Some(intent),
            delivery_key: Some(format!("auto-outcome:{}", run.id)),
            ..Default::default()
        },
        Some(ReturnFrom::Ended),
        force_unread,
        lease,
    )
    .await?;
    if sent.ok {
        mark_bot_outcome_returned(pool, &run.id).await?;
    }
    Ok(sent.ok)
}

/// TS `returnDelegatedReplyQuietly` (T22-6): a reply that
/// answers a request quietly goes straight to the requester
/// and stays out of this chat; undelivered, it stays visible.
pub async fn return_delegated_reply_quietly(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    text: &str,
    lease: Lease<'_>,
) -> Result<QuietReturn, BotMessagesError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(QuietReturn::Skipped);
    }
    let Some(loaded) = load_bot_message_context(
        pool,
        ring,
        &run.space_id,
        run.source_message_id.as_deref(),
    )
    .await?
    else {
        return Ok(QuietReturn::Skipped);
    };
    if loaded.context.return_to_message_id.is_none() {
        return Ok(QuietReturn::Skipped);
    }
    if !is_quiet_peer_request(loaded.context.intent, loaded.replies_to_own_request) {
        return Ok(QuietReturn::Skipped);
    }
    if run_turned_to_user(
        pool,
        ring,
        run,
        Some((loaded.context.from_bot_id.as_str(), text)),
        true,
        None,
    )
    .await?
    {
        return Ok(QuietReturn::Skipped);
    }
    if utf16_len(text) > BOT_MESSAGE_MAX_LENGTH {
        return Ok(QuietReturn::Undelivered);
    }
    let sent = message_bot(
        pool,
        ring,
        run,
        sender,
        &MessageBotInput {
            bot_id: Some(loaded.context.from_bot_id.clone()),
            message: text.to_owned(),
            intent: Some(BotMessageIntent::Result),
            delivery_key: Some(format!("auto-outcome:{}", run.id)),
            ..Default::default()
        },
        Some(ReturnFrom::Running),
        false,
        lease,
    )
    .await?;
    Ok(if sent.ok {
        QuietReturn::Sent
    } else {
        QuietReturn::Undelivered
    })
}

/// TS loop-guard stop text (T:236-250): the answer that
/// stopped the turn goes back as a result before it ends.
pub fn is_loop_guard_stop_text(text: &str) -> bool {
    const PREFIX: &str = "I got stuck calling ";
    const SUFFIX: &str = " times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach.";
    let Some(rest) = text.strip_prefix(PREFIX).and_then(|r| r.strip_suffix(SUFFIX)) else {
        return false;
    };
    let Some((name, count)) = rest.rsplit_once(" with ") else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let count = count.strip_prefix("nearly ").unwrap_or(count);
    let phrases = ["the same input", "the same result", "too many actions"];
    phrases.iter().any(|phrase| {
        count
            .strip_prefix(phrase)
            .and_then(|digits| digits.strip_prefix(' '))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// TS `reportBotMessageWait` (T22-7): one status notice per
/// pause, retried three attempts; only bot_message runs.
#[allow(clippy::too_many_arguments)]
pub async fn report_bot_message_wait(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    trigger: &str,
    ask: &str,
    wait_id: &str,
    lease: Lease<'_>,
) -> Result<(), BotMessagesError> {
    if trigger != "bot_message" {
        return Ok(());
    }
    let mut last_error = None;
    for _attempt in 0..3 {
        match send_wait_notice(pool, ring, run, sender, ask, wait_id, lease).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("attempts ran"))
}

#[allow(clippy::too_many_arguments)]
async fn send_wait_notice(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    ask: &str,
    wait_id: &str,
    lease: Lease<'_>,
) -> Result<(), BotMessagesError> {
    let Some(requester) = requester_bot_id(pool, ring, run).await? else {
        return Ok(());
    };
    let sent = message_bot(
        pool,
        ring,
        run,
        sender,
        &MessageBotInput {
            bot_id: Some(requester),
            message: bot_message_waiting_text(ask),
            intent: Some(BotMessageIntent::Status),
            delivery_key: Some(format!("waiting:{wait_id}")),
            ..Default::default()
        },
        Some(ReturnFrom::Waiting),
        true,
        lease,
    )
    .await?;
    if !sent.ok {
        tracing::warn!(
            run_id = %run.id,
            error = sent.error.as_deref().unwrap_or_default(),
            "bot message waiting notice was not delivered"
        );
    }
    Ok(())
}

/// TS `peerUpdateEndsQuietly` over the db reads.
pub async fn peer_update_ends_quietly(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
) -> Result<bool, BotMessagesError> {
    rakazo_db::bot_outcomes::peer_update_ends_quietly(pool, ring, run).await
}

/// The reconciler's outcome pass (T22-4): ended delegated
/// runs whose outcome never landed, oldest first.
pub async fn reconcile_bot_outcomes(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
) -> Result<usize, BotMessagesError> {
    const BATCH_SIZE: i64 = 100;
    const DELEGATED_EMPTY_NOTICE: &str =
        "The delegated bot completed its turn without a written summary.";
    let pending = pending_bot_outcomes(pool, BATCH_SIZE).await?;
    let mut returned = 0usize;
    for item in pending {
        let sender = BotSender {
            id: item.run.bot_id.clone(),
            name: item.sender_name.clone(),
        };
        let stuck_cancelled = item.status == "cancelled";
        let (written, progress_only) = bot_run_outcome_text(pool, ring, &item.run).await?;
        let loop_guard_stop = is_loop_guard_stop_text(&written);
        let intent = if loop_guard_stop {
            BotMessageIntent::Result
        } else if stuck_cancelled || (written.is_empty() && !progress_only) {
            BotMessageIntent::Status
        } else {
            outcome_intent(progress_only)
        };
        let text = if stuck_cancelled {
            item.error.clone().unwrap_or_default()
        } else if !written.is_empty() || progress_only {
            written
        } else {
            DELEGATED_EMPTY_NOTICE.to_owned()
        };
        let ok = return_bot_message_outcome(
            pool,
            ring,
            &item.run,
            &sender,
            &text,
            intent,
            stuck_cancelled && !loop_guard_stop,
            false,
            None,
        )
        .await?;
        if ok {
            returned += 1;
        } else {
            touch_run_updated_at(pool, &item.run.id).await?;
        }
    }
    Ok(returned)
}

/// Dispatch hook helper: return the outcome for a run id
/// (loads the run; non-delegated runs are a no-op).
#[allow(clippy::too_many_arguments)]
pub async fn return_outcome_for_run(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    text: &str,
    intent: BotMessageIntent,
    force_unread: bool,
    failed: bool,
    lease: Lease<'_>,
) -> Result<bool, BotMessagesError> {
    let Some((run, sender, trigger)) = load_run_sender(pool, run_id).await? else {
        return Ok(false);
    };
    if trigger != "bot_message" {
        return Ok(false);
    }
    return_bot_message_outcome(pool, ring, &run, &sender, text, intent, force_unread, failed, lease)
        .await
}

/// The executor's canonical lease as owned parts (for the
/// outcome deliveries' history assert).
pub fn executor_lease(
    executor: &crate::run_tools::execute::RunToolExecutor,
) -> Option<(String, i32)> {
    executor
        .context()
        .lease
        .as_ref()
        .map(|lease| (lease.owner.clone(), lease.fence))
}

/// Dispatch quiet-return hook: load the run and try the
/// quiet delegated reply for its final text.
pub async fn quiet_return_for_run(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    text: &str,
    lease: Option<(String, i32)>,
) -> Result<QuietReturn, BotMessagesError> {
    let Some((run, sender, trigger)) = load_run_sender(pool, run_id).await? else {
        return Ok(QuietReturn::Skipped);
    };
    if trigger != "bot_message" {
        return Ok(QuietReturn::Skipped);
    }
    let lease_ref = lease.as_ref().map(|(owner, fence)| (owner.as_str(), *fence));
    return_delegated_reply_quietly(pool, ring, &run, &sender, text, lease_ref).await
}

/// Dispatch failure hook (TS run-fail): a delegated run's
/// failure goes back to the requester as an unread status.
pub async fn return_failure_outcome_for_run(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    message: &str,
    lease: Option<(String, i32)>,
) -> Result<bool, BotMessagesError> {
    let lease_ref = lease.as_ref().map(|(owner, fence)| (owner.as_str(), *fence));
    return_outcome_for_run(
        pool,
        ring,
        run_id,
        message,
        BotMessageIntent::Status,
        true,
        true,
        lease_ref,
    )
    .await
}

/// The pool outcome returns ride, on PG runs (dispatch).
pub fn pg_pool_of(store: &crate::run_store::RunStore) -> Option<PgPool> {
    match store {
        crate::run_store::RunStore::Pg(store) => Some(store.pool().clone()),
        crate::run_store::RunStore::Memory(_) => None,
    }
}

/// Dispatch failure hook with the executor's lease and the
/// warn-and-carry-on handling TS run-fail does.
pub async fn dispatch_failure_return(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    message: &str,
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
) {
    let lease = executor.and_then(executor_lease);
    if let Err(error) = return_failure_outcome_for_run(pool, ring, run_id, message, lease).await {
        tracing::warn!(run_id, error = %error, "bot failure outcome return failed; the pass will retry");
    }
}

/// Dispatch completion hook: the written final reply goes
/// back as a result after the completion commits.
pub async fn dispatch_completed_return(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    text: &str,
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
) {
    let lease = executor.and_then(executor_lease);
    let lease_ref = lease.as_ref().map(|(owner, fence)| (owner.as_str(), *fence));
    if let Err(error) = return_outcome_for_run(
        pool,
        ring,
        run_id,
        text,
        BotMessageIntent::Result,
        false,
        false,
        lease_ref,
    )
    .await
    {
        tracing::warn!(run_id, error = %error, "bot outcome return failed; the pass will retry");
    }
}

/// Dispatch quiet hook: failures keep the reply visible.
pub async fn dispatch_quiet_return(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    text: &str,
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
) -> QuietReturn {
    let lease = executor.and_then(executor_lease);
    match quiet_return_for_run(pool, ring, run_id, text, lease).await {
        Ok(quiet) => quiet,
        Err(error) => {
            tracing::warn!(run_id, error = %error, "quiet delegated reply failed; keeping the reply visible");
            QuietReturn::Skipped
        }
    }
}

/// The completion settle for a saved PG thread (TOOL-22
/// quiet flow + H8 persist): a quietly returned reply
/// settles without its text message; an undelivered one
/// persists inline for the user.
#[allow(clippy::too_many_arguments)]
pub async fn settle_bot_completion(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    store: &crate::run_store::RunStore,
    executor: Option<&crate::run_tools::execute::RunToolExecutor>,
    run_id: &str,
    bot_id: &str,
    thread_id: &str,
    fence: i64,
    text: Option<&str>,
) -> Result<bool, String> {
    use rakazo_contracts::ids::RunStatus;
    let trimmed = text.filter(|t| !t.trim().is_empty());
    let mut quiet = QuietReturn::Skipped;
    if let Some(final_text) = trimmed {
        quiet = dispatch_quiet_return(pool, ring, run_id, final_text, executor).await;
    }
    match trimmed {
        Some(_) if quiet == QuietReturn::Sent => store
            .transition_fenced(run_id, RunStatus::Completed, fence)
            .await
            .map_err(|e| e.to_string()),
        Some(final_text) => crate::bot_message::persist_bot_completion(
            pool,
            ring,
            run_id,
            bot_id,
            thread_id,
            fence,
            final_text,
            (quiet == QuietReturn::Undelivered).then_some(true),
        )
        .await
        .map_err(|e| format!("bot completion storage failed: {e}")),
        None => store
            .transition_fenced(run_id, RunStatus::Completed, fence)
            .await
            .map_err(|e| e.to_string()),
    }
}
