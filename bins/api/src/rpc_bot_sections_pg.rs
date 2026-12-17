//! Bot list sections and the picture bot on Postgres (ACC-10):
//! `botSections.*` (S1-S8) and `botAvatars.*` (A1-A2).
//! TS sources: packages/db/src/bots/bot-repository.ts (sections,
//! `createBot`), apps/api/src/routes/bot-avatars.ts (the designer
//! bot and the generation answer).

use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use rakazo_contracts::bots::{BOT_SECTION_NAME_MAX_LENGTH, CreateBotInput};
use rakazo_contracts::bots_rpc::{
    CreateBotSectionInput, RemoveBotSectionInput, UpdateBotSectionInput,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::bot_sections::{self, BotSectionsError, SectionTarget};
use rakazo_db::space_policy;

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};
use crate::store::BotNameSource;
use crate::store_pg::{PgStore, PgStoreError};

type Result<T> = std::result::Result<T, RpcError>;

/// A2: whether the person has a source for making pictures. The
/// models area supplies the real answer (own models or hosted
/// within the server's allowance); until it lands, nobody does.
pub(crate) trait PictureSource: Send + Sync {
    fn available<'a>(
        &'a self,
        actor: &'a Actor,
    ) -> Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;
}

/// The empty picture source (ACC-10 A2).
pub(crate) struct NoPictureSource;

impl PictureSource for NoPictureSource {
    fn available<'a>(
        &'a self,
        _actor: &'a Actor,
    ) -> Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }
}

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Bot sections storage failed".into(),
        status: 500,
    }
}

fn sections_error(error: BotSectionsError) -> RpcError {
    match error {
        BotSectionsError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".into(),
            status: 404,
        },
        BotSectionsError::NameConflict => RpcError {
            code: "CONFLICT",
            message: "Section name already used".into(),
            status: 409,
        },
        BotSectionsError::Paused => RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".into(),
            status: 403,
        },
        BotSectionsError::Deleting => RpcError {
            code: "CONFLICT",
            message: "Space deletion is already in progress".into(),
            status: 409,
        },
        BotSectionsError::Storage(detail) => {
            tracing::warn!(error = %detail, "bot sections storage failed");
            storage_error()
        }
    }
}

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
            message: message.to_string(),
            status: 403,
        },
        PgStoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "Chat moved".into(),
            status: 409,
        },
        PgStoreError::Db(detail) => {
            tracing::warn!(error = %detail, "postgres store error");
            storage_error()
        }
    }
}

fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_output<T: serde::Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| storage_error())
}

/// S2: the name trimmed, 1 to 60 chars.
fn section_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > BOT_SECTION_NAME_MAX_LENGTH {
        return Err(RpcError::bad_request(
            "botSections input is invalid: name".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// `botSections/list` (S1).
pub(crate) async fn list(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let sections = bot_sections::list(&pg.pool, call.context.actor.space_id.as_str())
        .await
        .map_err(sections_error)?;
    to_output(sections)
}

/// `botSections/create` (S2-S6).
pub(crate) async fn create(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let parsed: CreateBotSectionInput = parse(call.input, "botSections.create")?;
    if parsed.bot_id.is_some() && parsed.group_id.is_some() {
        return Err(RpcError::bad_request(
            "Provide at most one of botId or groupId".to_string(),
        ));
    }
    let name = section_name(&parsed.name)?;
    let target = match (&parsed.bot_id, &parsed.group_id) {
        (Some(bot_id), _) => Some(SectionTarget::Bot(bot_id.as_str())),
        (None, Some(group_id)) => Some(SectionTarget::Group(group_id.as_str())),
        (None, None) => None,
    };
    let actor = &call.context.actor;
    let section = bot_sections::create(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &name,
        target,
    )
    .await
    .map_err(sections_error)?;
    to_output(section)
}

/// `botSections/update` (S7).
pub(crate) async fn update(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let parsed: UpdateBotSectionInput = parse(call.input, "botSections.update")?;
    let name = section_name(&parsed.name)?;
    let actor = &call.context.actor;
    let section = bot_sections::rename(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &parsed.section_id,
        &name,
    )
    .await
    .map_err(sections_error)?;
    to_output(section)
}

/// `botSections/remove` (S8).
pub(crate) async fn remove(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let parsed: RemoveBotSectionInput = parse(call.input, "botSections.remove")?;
    let actor = &call.context.actor;
    let removed = bot_sections::remove(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &parsed.section_id,
    )
    .await
    .map_err(sections_error)?;
    to_output(removed)
}

/// `botAvatars/generation` (A2).
pub(crate) async fn generation(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let available = pg.picture_source.available(&call.context.actor).await;
    Ok(json!({ "available": available }))
}

/// `botAvatars/createDesigner` (A1): the same refusals as
/// `bots/create` — the space lock and state, then the owner's rule
/// on who creates bots — then the bot, with no greeting run.
pub(crate) async fn create_designer(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let actor = &call.context.actor;
    let space_id = actor.space_id.as_str();
    let user_id = actor.user_id.as_str();
    let store = PgStore::new(pg.pool.clone());
    let mut tx = pg
        .pool
        .begin()
        .await
        .map_err(|error| storage_error_logged(&error))?;
    crate::auth_home_pg::set_workspace_tenant(&mut tx, space_id, user_id)
        .await
        .map_err(|error| storage_error_logged(&error))?;
    bot_sections::lock_space_for_creation(&mut tx, space_id, user_id)
        .await
        .map_err(sections_error)?;
    space_policy::lock_policy(&mut tx, space_id, false)
        .await
        .map_err(|error| storage_error_logged(&error))?;
    if !space_policy::may_create_bots(&mut tx, space_id, user_id)
        .await
        .map_err(|error| storage_error_logged(&error))?
    {
        return Err(RpcError {
            code: "FORBIDDEN",
            message: "Only this Space's owner can create bots here".into(),
            status: 403,
        });
    }
    let bot_id = store
        .create_bot_on(
            &mut tx,
            actor,
            &CreateBotInput {
                name: "Avatar designer".to_owned(),
                description: String::new(),
                instructions: String::new(),
                notify_on_finish: true,
                ..CreateBotInput::default()
            },
            BotNameSource::Request,
        )
        .await
        .map_err(store_error)?;
    tx.commit()
        .await
        .map_err(|error| storage_error_logged(&error))?;
    let bot = store.get_bot(actor, &bot_id).await.map_err(store_error)?;
    to_output(bot)
}

fn storage_error_logged(error: &dyn std::fmt::Display) -> RpcError {
    tracing::warn!(error = %error, "bot sections storage failed");
    storage_error()
}

/// The empty picture source as the area's default (A2).
pub(crate) fn no_picture_source() -> Arc<dyn PictureSource> {
    Arc::new(NoPictureSource)
}
