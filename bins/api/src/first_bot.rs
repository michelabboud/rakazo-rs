//! The space's first bot (ACC-8 F1-F6) and its greeting run (G1-G5):
//! find the Chief that is there, or create one for a person with no
//! chat history, then greet it and post the focus card, each
//! best-effort in that order.
//! TS sources: apps/api/src/account/first-bot.ts,
//! bots/bot-intro.ts.

use serde_json::{Value, json};
use sqlx::Row;

use rakazo_contracts::bots::{CreateBotInput, FIRST_BOT_SPAWN_KEY};
use rakazo_contracts::bots_avatar::BOT_COLOR_LIST;
use rakazo_contracts::ids::Actor;
use rakazo_core::bot_intro::{BotIntroSignupSurvey, bot_intro_prompt};
use rakazo_db::onboarding_chat::{existing_first_bot, has_chat_history, introduce_bot};
use rakazo_db::space_policy;

use crate::ai_recipients::env_trimmed;
use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};
use crate::rpc_onboarding_pg::{db_error, storage_error};
use crate::store_pg::{PgStore, PgStoreError};

type Result<T> = std::result::Result<T, RpcError>;

fn store_error(error: PgStoreError) -> RpcError {
    match error {
        PgStoreError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".into(),
            status: 404,
        },
        PgStoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        PgStoreError::BadRequest(message) => RpcError::bad_request(message),
        PgStoreError::Forbidden(message) => RpcError {
            code: "FORBIDDEN",
            message: message.to_owned(),
            status: 403,
        },
        PgStoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "Chat moved".into(),
            status: 409,
        },
        PgStoreError::Db(detail) => storage_error(&detail),
    }
}

/// `onboarding/firstBot` (F1-F6).
pub(crate) async fn first_bot(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let space_id = call.context.actor.space_id.as_str();
    let user_id = call.context.actor.user_id.as_str();
    let existing = existing_first_bot(&pg.pool, space_id, user_id)
        .await
        .map_err(|error| db_error(&error))?;
    let bot_id = match existing {
        Some(bot_id) => Some(bot_id),
        None => match create_first_bot(pg, call).await? {
            Some(bot_id) => Some(bot_id),
            // F6: another device may have made Chief between the reads.
            None => existing_first_bot(&pg.pool, space_id, user_id)
                .await
                .map_err(|error| db_error(&error))?,
        },
    };
    Ok(json!({ "botId": bot_id }))
}

/// F2-F5: create Chief only for a person with no chat history, unless
/// the space's owner bars member bot creation (F4: no bot, no error).
async fn create_first_bot(pg: &AccountPg, call: &Call<'_>) -> Result<Option<String>> {
    let actor = &call.context.actor;
    let space_id = actor.space_id.as_str();
    let user_id = actor.user_id.as_str();
    if has_chat_history(&pg.pool, space_id, user_id)
        .await
        .map_err(|error| db_error(&error))?
    {
        return Ok(None);
    }
    let may_create = {
        let mut conn = pg
            .pool
            .acquire()
            .await
            .map_err(|error| storage_error(&error.to_string()))?;
        space_policy::may_create_bots(&mut conn, space_id, user_id)
            .await
            .map_err(|error| storage_error(&error.to_string()))?
    };
    if !may_create {
        return Ok(None);
    }
    // F3: Chief with empty description and instructions, orange, spawn key.
    let color = BOT_COLOR_LIST
        .iter()
        .find(|color| color.id == "orange")
        .map(|color| color.hex.to_owned());
    let store = PgStore::new(pg.pool.clone());
    let bot = store
        .create_bot(
            actor,
            &CreateBotInput {
                name: "Chief".to_owned(),
                description: String::new(),
                instructions: String::new(),
                notify_on_finish: true,
                color,
                spawn_key: Some(FIRST_BOT_SPAWN_KEY.to_owned()),
                ..CreateBotInput::default()
            },
        )
        .await
        .map_err(store_error)?;
    // F5: greeting first, then the focus card; each failure is logged
    // and changes nothing else.
    if let Err(error) = introduce(pg, actor, &bot).await {
        tracing::warn!(
            "first bot intro run failed: {}: {}",
            error.code,
            error.message
        );
    }
    let focus = crate::rpc_onboarding_pg::prompt_focus_for(pg, call, &bot.id).await;
    if let Err(error) = focus {
        tracing::warn!(
            "first bot focus prompt failed: {}: {}",
            error.code,
            error.message
        );
    }
    Ok(Some(bot.id.clone()))
}

/// G1-G5 (TS `enqueueBotIntroRun`): nothing when the bot has no own
/// chat, the runtime is scripted, or no model is usable; else the
/// queued `created` run with the word-for-word prompt.
async fn introduce(pg: &AccountPg, actor: &Actor, bot: &rakazo_contracts::bots::Bot) -> Result<()> {
    if bot.thread_id.is_empty() {
        return Ok(());
    }
    if env_trimmed("AGENT_RUNTIME").as_deref() == Some("scripted") {
        return Ok(());
    }
    if pg.model.of(actor).needs_model {
        return Ok(());
    }
    let space_id = actor.space_id.as_str();
    let user_id = actor.user_id.as_str();
    let is_first_bot = bot.spawn_key.as_deref() == Some(FIRST_BOT_SPAWN_KEY);
    let user_name: Option<String> = sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .fetch_optional(&pg.pool)
        .await
        .map_err(|error| storage_error(&error.to_string()))?;
    let space_row =
        sqlx::query(r#"SELECT name, "isDefault", "createdByUserId" FROM spaces WHERE id = $1"#)
            .bind(space_id)
            .fetch_optional(&pg.pool)
            .await
            .map_err(|error| storage_error(&error.to_string()))?;
    let (space_name, is_default, created_by) = match &space_row {
        Some(row) => (
            row.try_get::<String, _>("name").unwrap_or_default(),
            row.try_get::<bool, _>("isDefault").unwrap_or(false),
            row.try_get::<Option<String>, _>("createdByUserId")
                .unwrap_or_default(),
        ),
        None => (String::new(), false, None),
    };
    // G3: survey answers only for the first bot in a default space
    // this person created.
    let survey = if is_first_bot && is_default && created_by.as_deref() == Some(user_id) {
        let row = sqlx::query(
            r#"SELECT "use", "teamSize", reason FROM signup_surveys WHERE "userId" = $1"#,
        )
        .bind(user_id)
        .fetch_optional(&pg.pool)
        .await
        .map_err(|error| storage_error(&error.to_string()))?;
        row.map(|row| BotIntroSignupSurvey {
            use_: row.try_get("use").unwrap_or_default(),
            team_size: row.try_get("teamSize").unwrap_or_default(),
            reason: row.try_get("reason").unwrap_or_default(),
        })
    } else {
        None
    };
    let space_name =
        (!is_default && !space_name.trim().is_empty()).then(|| space_name.trim().to_owned());
    let prompt = bot_intro_prompt(
        &rakazo_auth::social::display_name(user_name.as_deref(), ""),
        space_name.as_deref(),
        &bot.disabled_builtin_tools,
        survey.as_ref(),
    );
    introduce_bot(
        &pg.pool,
        pg.keys.as_deref(),
        space_id,
        user_id,
        &bot.id,
        &bot.thread_id,
        &prompt,
    )
    .await
    .map_err(|error| db_error(&error))?;
    Ok(())
}
