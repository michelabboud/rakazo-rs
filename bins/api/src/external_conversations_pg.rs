//! `externalConversations.*` over Postgres (MSG-26): the
//! channel settings of TS
//! `packages/db/src/spaces/external-conversations.ts` —
//! bot choices, the compare-and-swap policy update (with
//! the space roster signal after it), the waiting ask
//! messages of the channel's own thread, and answering a
//! card in that thread through the same commit as
//! `threads/answer`. Input parsing mirrors the seeded
//! handlers in `rpc_misc2.rs`.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_contracts::threads_external::{
    ExternalConversationPolicy, validate_automated_sender_policies,
};
use rakazo_contracts::threads_rpc::{
    ExternalConversationAnswerInput, card_answer_answers_or_dismisses, card_answer_saves_login,
};
use rakazo_db::error::DbError;
use rakazo_db::external_conversations::{UpdatePolicyError, bot_choices as db_bot_choices};
use rakazo_db::external_conversations::{
    own_thread, update_policy as db_update_policy, waiting_ask_messages,
};

use crate::rpc::RpcError;
use crate::rpc_misc2::{conflict, isolation_not_found, parse, require};
use crate::rpc_thread_answers_pg::{ThreadAnswersPgState, answer_card};

fn storage(error: DbError) -> RpcError {
    tracing::error!(error = %error, "external conversation storage failed");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal Server Error".into(),
        status: 500,
    }
}

fn conversation_id(input: &Value, procedure: &str) -> Result<String, RpcError> {
    input
        .get("externalConversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            RpcError::bad_request(format!(
                "{procedure} input is invalid: missing externalConversationId"
            ))
        })
}

/// `externalConversations.botChoices`: the bots this
/// channel may answer as (empty unless it can move, E4).
pub(crate) async fn bot_choices(
    pool: &PgPool,
    actor: &Actor,
    input: &Value,
) -> Result<Value, RpcError> {
    let id = conversation_id(input, "externalConversations.botChoices")?;
    let rows = db_bot_choices(pool, &id, actor.space_id.as_str(), actor.user_id.as_str())
        .await
        .map_err(storage)?;
    Ok(json!(
        rows.iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect::<Vec<_>>()
    ))
}

/// `externalConversations.updatePolicy`: the CAS policy
/// write (E2, E3); the roster signal follows a win (E7).
pub(crate) async fn update_policy(
    pool: &PgPool,
    actor: &Actor,
    input: &Value,
) -> Result<Value, RpcError> {
    let id = conversation_id(input, "externalConversations.updatePolicy")?;
    let policy: ExternalConversationPolicy = {
        let mut body = Map::new();
        for key in [
            "teamChatAmbientEnabled",
            "teamChatRules",
            "automatedSenderPolicies",
        ] {
            if let Some(v) = input.get(key) {
                body.insert(key.to_string(), v.clone());
            }
        }
        if !body.contains_key("automatedSenderPolicies") {
            body.insert("automatedSenderPolicies".into(), json!({}));
        }
        parse(&Value::Object(body), "externalConversations.updatePolicy")?
    };
    if let Err(errors) = validate_automated_sender_policies(&policy.automated_sender_policies) {
        return Err(RpcError::bad_request(format!(
            "externalConversations.updatePolicy input is invalid: {errors}"
        )));
    }
    let previous: Option<ExternalConversationPolicy> = match input.get("previousPolicy") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse(
            v,
            "externalConversations.updatePolicy.previousPolicy",
        )?),
    };
    let bot_id = input
        .get("botId")
        .and_then(Value::as_str)
        .map(str::to_string);
    match db_update_policy(
        pool,
        &id,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &policy,
        previous.as_ref(),
        bot_id.as_deref(),
    )
    .await
    {
        Ok(policy) => {
            rakazo_db::change_signals::roster(pool, &[actor.space_id.as_str()], &[]);
            Ok(json!(policy))
        }
        Err(UpdatePolicyError::NotFound) => Err(isolation_not_found()),
        Err(UpdatePolicyError::Conflict) => {
            Err(conflict("This conversation changed. Reload its settings."))
        }
        Err(UpdatePolicyError::Db(error)) => Err(storage(error)),
    }
}

/// `externalConversations.asks`: the channel thread's
/// title and its waiting-input ask messages (E5).
pub(crate) async fn asks(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    actor: &Actor,
    input: &Value,
) -> Result<Value, RpcError> {
    let id = conversation_id(input, "externalConversations.asks")?;
    let Some(own) = own_thread(pool, &id, actor.space_id.as_str(), actor.user_id.as_str())
        .await
        .map_err(storage)?
    else {
        return Err(isolation_not_found());
    };
    let messages = waiting_ask_messages(pool, ring, &own.thread_id)
        .await
        .map_err(storage)?;
    Ok(json!({ "title": own.title, "messages": messages }))
}

/// `externalConversations.answer`: answer a card of the
/// channel's own thread (E6), the same commit as
/// `threads/answer` at this thread.
pub(crate) async fn answer(
    pool: &PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    actor: &Actor,
    input: &Value,
) -> Result<Value, RpcError> {
    let parsed: ExternalConversationAnswerInput = parse(input, "externalConversations.answer")?;
    let card = &parsed.answer;
    require(
        !card.run_id.is_empty() && !card.message_id.is_empty(),
        "runId and messageId are required",
    )?;
    require(
        card_answer_saves_login(card),
        "Only a website login can be used without saving it",
    )?;
    require(
        card_answer_answers_or_dismisses(card),
        "Send either an answer or a dismissal",
    )?;
    let _ = conversation_id(input, "externalConversations.answer")?;
    if parsed.external_conversation_id.is_empty() {
        return Err(RpcError::bad_request(
            "externalConversations.answer input is invalid: missing externalConversationId",
        ));
    }
    let Some(own) = own_thread(
        pool,
        &parsed.external_conversation_id,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
    )
    .await
    .map_err(storage)?
    else {
        return Err(isolation_not_found());
    };
    let state = ThreadAnswersPgState {
        pool: pool.clone(),
        ring,
    };
    answer_card(&state, actor, &own.thread_id, card).await
}
