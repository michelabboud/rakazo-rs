//! `onboarding/*` on Postgres (ACC-8): the first-bot greeting flow,
//! the focus card, and flipping app cards to connected. The catalog
//! ask for C4/A4 runs through [`AppCatalogs`]; the empty default has
//! no provider, so C5 applies and A4 writes nothing.
//! TS sources: apps/api/src/routes/onboarding.ts,
//! account/onboarding.ts.

use std::pin::Pin;

use serde_json::{Value, json};

use rakazo_contracts::ids::Actor;
use rakazo_contracts::integrations::ConnectionCatalogItem;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_core::app_connect::{
    MCP_PRESET_CONNECTOR_ID, app_connect_card, match_app_catalog, mcp_preset_for_block,
};
use rakazo_db::onboarding_chat::{
    ChoiceAnswer, MarkConnected, OnboardingError, answer_pending_choice, assert_thread_visible,
    mark_app_connected, organization_connection, post_bot_message, preset_connected,
    prompt_focus as prompt_focus_tx, require_bot_thread, resolve_group_for_thread, start_first_bot,
};

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};
use crate::rpc_space_settings_pg::tenant_error;

/// Connected-app catalogs (ACC-8 step 4): every managed provider's
/// apps for the focus card, and one connector's catalog for the
/// connected flip. No plan delivers the managed providers' catalogs
/// yet; the empty implementation below stands in.
pub(crate) trait AppCatalogs: Send + Sync {
    fn all<'a>(
        &'a self,
        actor: &'a Actor,
        bot_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Vec<ConnectionCatalogItem>> + Send + 'a>>;
    fn one<'a>(
        &'a self,
        actor: &'a Actor,
        bot_id: &'a str,
        connector_id: &'a str,
        provider: &'a str,
    ) -> Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<Vec<ConnectionCatalogItem>, String>,
                > + Send
                + 'a,
        >,
    >;
    /// Whether a provider serves this connector at all (TS
    /// `connectors.managed(connectorId)`): absent means the call
    /// writes nothing.
    fn managed(&self, connector_id: &str) -> bool;
    fn default_connector(&self) -> &str;
}

/// The default: no provider serves any connector.
pub(crate) struct EmptyAppCatalogs;

impl AppCatalogs for EmptyAppCatalogs {
    fn all<'a>(
        &'a self,
        _actor: &'a Actor,
        _bot_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Vec<ConnectionCatalogItem>> + Send + 'a>> {
        Box::pin(async move { Vec::new() })
    }

    fn one<'a>(
        &'a self,
        _actor: &'a Actor,
        _bot_id: &'a str,
        _connector_id: &'a str,
        _provider: &'a str,
    ) -> Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<Vec<ConnectionCatalogItem>, String>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn managed(&self, _connector_id: &str) -> bool {
        false
    }

    fn default_connector(&self) -> &str {
        ""
    }
}

fn bad_input(procedure: &str, field: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {field}"))
}

pub(crate) fn storage_error(detail: &str) -> RpcError {
    tracing::error!("onboarding storage failed: {detail}");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

fn not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".into(),
        status: 404,
    }
}

pub(crate) fn db_error(error: &OnboardingError) -> RpcError {
    match error {
        OnboardingError::NotFound => not_found(),
        OnboardingError::Tenant(tenant) => tenant_error(tenant),
        OnboardingError::Storage(detail) => storage_error(&detail.to_string()),
    }
}

type Result<T> = std::result::Result<T, RpcError>;

fn ring(pg: &AccountPg) -> Option<&rakazo_auth::content_rows::ContentKeyRing> {
    pg.keys.as_deref()
}

fn actor_ids<'a>(call: &Call<'a>) -> (&'a str, &'a str) {
    (
        call.context.actor.space_id.as_str(),
        call.context.actor.user_id.as_str(),
    )
}

fn req_string(call: &Call<'_>, procedure: &str, field: &str) -> Result<String> {
    match call.input.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(bad_input(procedure, field)),
    }
}

fn opt_string(call: &Call<'_>, procedure: &str, field: &str) -> Result<Option<String>> {
    match call.input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(bad_input(procedure, field)),
    }
}

fn ok() -> Value {
    json!({ "ok": true })
}

/// The focus card's options as the db transaction posts them (Q2).
pub(crate) fn focus_option_triples() -> Vec<(&'static str, &'static str, &'static str)> {
    crate::rpc_account::FOCUS_OPTIONS
        .iter()
        .map(|option| (option.id, option.letter, option.label))
        .collect()
}

/// `onboarding/start` (S1).
pub(crate) async fn start(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let bot_id = req_string(call, "onboarding.start", "botId")?;
    let (space_id, user_id) = actor_ids(call);
    let first_bot = start_first_bot(&pg.pool, space_id, user_id, &bot_id)
        .await
        .map_err(|error| db_error(&error))?;
    Ok(json!({ "ok": true, "firstBot": first_bot }))
}

/// `onboarding/promptFocus` (Q1-Q3). Also called by the first-bot
/// flow with the bot's thread already known.
pub(crate) async fn prompt_focus(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let bot_id = req_string(call, "onboarding.promptFocus", "botId")?;
    prompt_focus_for(pg, call, &bot_id).await?;
    Ok(ok())
}

pub(crate) async fn prompt_focus_for(
    pg: &AccountPg,
    call: &Call<'_>,
    bot_id: &str,
) -> Result<bool> {
    let (space_id, user_id) = actor_ids(call);
    let thread_id = require_bot_thread(&pg.pool, space_id, user_id, bot_id)
        .await
        .map_err(|error| db_error(&error))?;
    prompt_focus_tx(
        &pg.pool,
        ring(pg),
        space_id,
        user_id,
        bot_id,
        &thread_id,
        &focus_option_triples(),
    )
    .await
    .map_err(|error| db_error(&error))
}

fn capitalize_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `onboarding/choose` (C1-C7). The answer commits before the catalog
/// is asked; a provider that fails or is too slow is left out (C4).
pub(crate) async fn choose(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let bot_id = req_string(call, "onboarding.choose", "botId")?;
    let option_id = req_string(call, "onboarding.choose", "optionId")?;
    // C1: an unknown option is the unknown-id 404, before anything is read.
    let Some(option) = crate::rpc_account::FOCUS_OPTIONS
        .iter()
        .find(|option| option.id == option_id)
    else {
        return Err(not_found());
    };
    let (space_id, user_id) = actor_ids(call);
    let thread_id = require_bot_thread(&pg.pool, space_id, user_id, &bot_id)
        .await
        .map_err(|error| db_error(&error))?;
    let claimed = answer_pending_choice(
        &pg.pool,
        ring(pg),
        space_id,
        user_id,
        &bot_id,
        &thread_id,
        &ChoiceAnswer::Set(option.id.to_owned()),
    )
    .await
    .map_err(|error| db_error(&error))?;
    if !claimed {
        return Ok(ok());
    }
    // N1: the answered opener is a product event (ACC-9).
    crate::rpc_onboarding_progress_pg::capture_event(
        &pg.events,
        user_id,
        rakazo_contracts::account::AnalyticsEvent::OnboardingOpenerAnswered {
            opener: rakazo_contracts::account::OnboardingOpener::FocusChoice,
            method: rakazo_contracts::account::OnboardingOpenerMethod::Option,
            option_id: Some(option.id.to_owned()),
        },
        None,
        &[],
    );
    let post = |blocks: Value, mark_unread: bool| {
        let pool = pg.pool.clone();
        let ring_keys = pg.keys.clone();
        let (space_id, user_id, bot_id, thread_id) = (
            space_id.to_owned(),
            user_id.to_owned(),
            bot_id.clone(),
            thread_id.clone(),
        );
        async move {
            post_bot_message(
                &pool,
                ring_keys.as_deref(),
                &space_id,
                &user_id,
                &bot_id,
                &thread_id,
                &blocks,
                mark_unread,
            )
            .await
            .map_err(|error| db_error(&error))
        }
    };
    // C3.
    post(
        json!([{ "kind": "text", "text": format!(
            "Got it. {}. I’ll see what’s already connected so I don’t make you set something up twice.",
            capitalize_first(option.summary)
        ) }]),
        false,
    )
    .await?;
    // C4.
    let catalog = tokio::time::timeout(
        pg.catalog_timeout,
        pg.catalogs.all(&call.context.actor, &bot_id),
    )
    .await
    .unwrap_or_default();
    let cards: Vec<MessageBlock> = option
        .apps
        .iter()
        .filter_map(|slug| match_app_catalog(&catalog, slug))
        .map(app_connect_card)
        .collect();
    if cards.is_empty() {
        // C5.
        post(
            json!([{ "kind": "text", "text": "What would you like to work on first?" }]),
            true,
        )
        .await?;
        return Ok(ok());
    }
    // C6.
    let card_names: Vec<&str> = cards
        .iter()
        .filter_map(|card| match card {
            MessageBlock::AppConnect { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .filter(|name| !name.is_empty())
        .collect();
    let named = format!(
        "{}{}{}",
        card_names[..card_names.len().saturating_sub(1)].join(", "),
        if card_names.len() > 1 { ", and " } else { "" },
        // TS interpolates `cardNames.at(-1)` verbatim, `undefined` included.
        card_names.last().copied().unwrap_or("undefined")
    );
    post(
        json!([{ "kind": "text", "text": format!(
            "{named} are a good place to start. Connect them here and I’ll use what you already have."
        ) }]),
        true,
    )
    .await?;
    post(
        serde_json::to_value(&cards).map_err(|_| storage_error("card blocks"))?,
        true,
    )
    .await?;
    let count_word = match cards.len() {
        1 => "one",
        2 => "two",
        _ => "three",
    };
    post(
        json!([{ "kind": "text", "text": format!(
            "Hit those {count_word} and I’ll start pulling the picture."
        ) }]),
        true,
    )
    .await?;
    Ok(ok())
}

/// `onboarding/dismissFocus` (D1).
pub(crate) async fn dismiss_focus(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let bot_id = req_string(call, "onboarding.dismissFocus", "botId")?;
    let (space_id, user_id) = actor_ids(call);
    let thread_id = require_bot_thread(&pg.pool, space_id, user_id, &bot_id)
        .await
        .map_err(|error| db_error(&error))?;
    let claimed = answer_pending_choice(
        &pg.pool,
        ring(pg),
        space_id,
        user_id,
        &bot_id,
        &thread_id,
        &ChoiceAnswer::Dismissed,
    )
    .await
    .map_err(|error| db_error(&error))?;
    if claimed {
        // N1: the dismissed opener is a product event (ACC-9).
        crate::rpc_onboarding_progress_pg::capture_event(
            &pg.events,
            user_id,
            rakazo_contracts::account::AnalyticsEvent::OnboardingOpenerAnswered {
                opener: rakazo_contracts::account::OnboardingOpener::FocusChoice,
                method: rakazo_contracts::account::OnboardingOpenerMethod::Dismissed,
                option_id: None,
            },
            None,
            &[],
        );
    }
    Ok(ok())
}

/// `onboarding/appConnected` (A1-A10): resolve the chat and the
/// connection, then flip the cards in one transaction.
pub(crate) async fn app_connected(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let bot_id = req_string(call, "onboarding.appConnected", "botId")?;
    let provider = req_string(call, "onboarding.appConnected", "provider")?;
    let connector_input = opt_string(call, "onboarding.appConnected", "connectorId")?;
    let thread_input = opt_string(call, "onboarding.appConnected", "threadId")?;
    let message_id = opt_string(call, "onboarding.appConnected", "messageId")?;
    let organization_id = opt_string(call, "onboarding.appConnected", "organizationConnectionId")?;
    let (space_id, user_id) = actor_ids(call);

    // A1: the bot's own chat with the caller.
    let own_thread = require_bot_thread(&pg.pool, space_id, user_id, &bot_id)
        .await
        .map_err(|error| db_error(&error))?;
    // A2: another thread must be a group chat of this space the caller
    // can open, with this bot among its members.
    let (thread_id, chat_bot_ids) = match &thread_input {
        Some(candidate) if candidate != &own_thread => {
            assert_thread_visible(&pg.pool, space_id, user_id, candidate)
                .await
                .map_err(|error| db_error(&error))?;
            let (group_thread, members) =
                resolve_group_for_thread(&pg.pool, space_id, user_id, candidate)
                    .await
                    .map_err(|error| db_error(&error))?;
            if !members.iter().any(|member| member == &bot_id) {
                return Err(not_found());
            }
            (group_thread, members)
        }
        _ => (own_thread, vec![bot_id.clone()]),
    };

    let default_connector = pg.catalogs.default_connector().to_owned();
    let connector_id = connector_input.unwrap_or_else(|| default_connector.clone());
    let (slug, name, shared_id) = if connector_id == MCP_PRESET_CONNECTOR_ID {
        // A3: the preset must exist and be connected for this person.
        let Some(preset) = mcp_preset_for_block(Some(&connector_id), &provider) else {
            return Ok(ok());
        };
        let connected = preset_connected(&pg.pool, space_id, user_id, preset)
            .await
            .map_err(|error| db_error(&error))?;
        if !connected {
            return Ok(ok());
        }
        (preset.id.to_owned(), preset.name.to_owned(), None)
    } else {
        // A4.
        if !pg.catalogs.managed(&connector_id) {
            return Ok(ok());
        }
        let catalog = match tokio::time::timeout(
            pg.catalog_timeout,
            pg.catalogs
                .one(&call.context.actor, &bot_id, &connector_id, &provider),
        )
        .await
        {
            Ok(Ok(catalog)) => catalog,
            Ok(Err(detail)) => return Err(storage_error(&detail)),
            Err(_) => return Err(storage_error("app catalog timed out")),
        };
        let filtered: Vec<ConnectionCatalogItem> = catalog
            .into_iter()
            .filter(|entry| entry.connector_id == connector_id)
            .collect();
        let entry = match_app_catalog(&filtered, &provider);
        let effective_provider = entry
            .map(|entry| entry.slug.clone())
            .unwrap_or_else(|| provider.clone());
        let shared = match &organization_id {
            Some(id) => organization_connection(
                &pg.pool,
                space_id,
                user_id,
                id,
                &connector_id,
                &effective_provider,
            )
            .await
            .map_err(|error| db_error(&error))?,
            None => None,
        };
        let passed = if organization_id.is_some() {
            shared.is_some()
        } else {
            entry.is_some_and(|entry| entry.connected)
        };
        if !passed {
            return Ok(ok());
        }
        (
            effective_provider,
            entry
                .map(|entry| entry.name.clone())
                .unwrap_or_else(|| provider.clone()),
            shared,
        )
    };

    mark_app_connected(
        &pg.pool,
        ring(pg),
        &MarkConnected {
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
            bot_id,
            thread_id,
            chat_bot_ids,
            connector_id,
            slug,
            name,
            shared_id,
            message_id,
            default_connector_id: default_connector,
        },
    )
    .await
    .map_err(|error| db_error(&error))?;
    Ok(ok())
}
