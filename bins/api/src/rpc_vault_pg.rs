//! The vault mount over Postgres (ORG-16): `list`,
//! `bots`, `put`, `remove` over the real tables. In
//! Postgres mode the memory vault router serves none
//! of these four (see `rpc_groups_pg::mount`); `reveal`,
//! `import` and `activity` stay memory-served until
//! ORG-17. TS source: the `vault` block of
//! `apps/api/src/routes/bots.ts`.

use std::future::Future;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::Router;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_secrets::{
    BotSecretDestination, BotSecretMetadata, SettingsScope as WireScope, VaultBot,
    VaultListInput, VaultPolicy, VaultPreview as ContractPreview, VaultPutInput,
};
use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::SettingsScope;
use rakazo_db::secrets::SecretStore;
use rakazo_db::vault::access::{VaultItemBots, auth_type, other_site_origin};
use rakazo_db::vault::items::{
    RelabelInput, VaultItemView, default_vault_item_title, forget_bot_secret, list_vault_items,
    new_vault_item_name, relabel_vault_item,
};
use rakazo_db::vault::save::{PrepareInput, SaveDeps, normalize_destination, store_bot_secret};
use rakazo_db::vault::spaces::account_vault_spaces;
use rakazo_db::vault::{BotSecretScope, VaultError};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

/// One PG vault mount: the pool, the secret store and
/// the content key ring (when configured).
#[derive(Clone)]
pub struct VaultPgState {
    pub pool: PgPool,
    pub store: Arc<SecretStore>,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub transport: Arc<dyn rakazo_core::provider_transport::ProviderTransport>,
    pub origins_setting: String,
}

impl VaultPgState {
    pub fn new(
        pool: PgPool,
        store: Arc<SecretStore>,
        ring: Option<Arc<ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            store,
            ring,
            transport: Arc::new(
                rakazo_adapters::provider_transport::ReqwestProviderTransport::new(),
            ),
            origins_setting: rakazo_db::vault::providers::origins_setting_from_env(),
        }
    }

    fn provider_deps(&self) -> rakazo_db::vault::providers::ProviderDeps {
        rakazo_db::vault::providers::ProviderDeps {
            pool: self.pool.clone(),
            store: Arc::clone(&self.store),
            ring: self.ring.clone(),
            transport: Arc::clone(&self.transport),
            origins_setting: self.origins_setting.clone(),
        }
    }

    fn deps(&self) -> SaveDeps {
        SaveDeps {
            store: Arc::clone(&self.store),
            ring: self.ring.clone(),
        }
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(
    pool: PgPool,
    store: Arc<SecretStore>,
    ring: Option<Arc<ContentKeyRing>>,
) -> Router {
    build_router(VaultPgState::new(pool, store, ring), None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: VaultPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: VaultPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/vault/list", post(list_h))
        .route("/rpc/vault/bots", post(bots_h))
        .route("/rpc/vault/put", post(put_h))
        .route("/rpc/vault/remove", post(remove_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

async fn run_vault<F, Fut>(
    state: &VaultPgState,
    actor: &Option<Extension<ActorContext>>,
    body: &Bytes,
    work: F,
) -> Response
where
    F: FnOnce(VaultPgState, Actor, Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let result = async {
        let actor = require_actor(actor)?;
        let input = envelope_input(body)?;
        work(state.clone(), actor, input).await
    }
    .await;
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
    }
}

/// The TS vault errors: each refusal keeps its own
/// words and wire status; storage failures answer the
/// generic internal error (their text stays in the log).
pub(crate) fn vault_rpc_error(error: VaultError) -> RpcError {
    let status = error.status();
    let code = match status {
        400 => "BAD_REQUEST",
        404 => "NOT_FOUND",
        409 => "CONFLICT",
        _ => "INTERNAL",
    };
    let message = if matches!(error, VaultError::Database(_)) {
        tracing::error!(error = %error.message(), "vault procedure failed");
        "Internal server error".to_string()
    } else {
        error.message()
    };
    RpcError {
        code,
        message,
        status,
    }
}

fn scope_of(actor: &Actor, scope: Option<WireScope>, every_space: Option<bool>) -> BotSecretScope {
    BotSecretScope {
        user_id: actor.user_id.as_str().to_string(),
        space_id: actor.space_id.as_str().to_string(),
        vault: scope.map(|scope| match scope {
            WireScope::Account => SettingsScope::Account,
            WireScope::Space => SettingsScope::Space,
        }),
        bot_id: None,
        every_space: every_space.unwrap_or(false),
    }
}

fn iso(millis: chrono::NaiveDateTime) -> String {
    millis.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// One item as the owner list shows it (TS
/// `botSecretMetadataDto`): a destination that no
/// longer passes becomes `auth: null` so the item
/// stays removable, and an unknown policy reads allow.
fn item_dto(view: &VaultItemView) -> BotSecretMetadata {
    let parsed = auth_type(&view.auth);
    let auth = parsed.and_then(|candidate| {
        let destination = BotSecretDestination {
            name: view.name.clone(),
            origin: view.origin.clone(),
            auth: candidate,
        };
        normalize_destination(&destination)
            .ok()
            .map(|normalized| normalized.auth)
    });
    let policy = match view.policy.as_str() {
        "off" => Some(VaultPolicy::Off),
        "ask" => Some(VaultPolicy::Ask),
        _ => Some(VaultPolicy::Allow),
    };
    let is_login = auth.as_ref().is_some_and(|candidate| candidate.type_str() == "login");
    let preview = match (&auth, &view.preview) {
        (Some(candidate), Some(preview))
            if matches!(candidate.type_str(), "login" | "card" | "contact") =>
        {
            Some(ContractPreview {
                username: preview.username.clone(),
                otp: preview.otp.then_some(true),
                card: preview.card.clone(),
                contact: preview.contact.clone(),
            })
        }
        _ => None,
    };
    BotSecretMetadata {
        name: view.name.clone(),
        origin: view.origin.clone(),
        auth,
        title: view.title.clone(),
        note: view.note.clone(),
        preview,
        policy,
        all_bots: Some(view.all_bots),
        bot_ids: Some(view.bot_ids.clone()),
        also_on: is_login.then_some(view.also_on.clone()),
        created_at: iso(view.created_at),
        updated_at: iso(view.updated_at),
    }
}

async fn item_dto_by_name(
    state: &VaultPgState,
    scope: &BotSecretScope,
    name: &str,
) -> Result<BotSecretMetadata, RpcError> {
    let rows = list_vault_items(
        &state.pool,
        &state.store,
        state.ring.as_ref(),
        scope,
        Some(name),
        true,
    )
    .await
    .map_err(vault_rpc_error)?;
    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| RpcError::conflict("Credential was not saved"))?;
    Ok(item_dto(&row))
}

async fn list_h(
    State(state): State<VaultPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_vault(&state, &actor, &body, |state, actor, input| async move {
        let parsed: VaultListInput = if input.is_null() {
            serde_json::from_value(json!({}))
                .map_err(|error| bad_request(format!("vault.list input is invalid: {error}")))?
        } else {
            serde_json::from_value(input)
                .map_err(|error| bad_request(format!("vault.list input is invalid: {error}")))?
        };
        let scope = scope_of(&actor, parsed.scope.scope, parsed.every_space);
        // M10: the vault is mirrored before it is shown;
        // a failed refresh is logged and the list answered.
        if let Err(error) =
            rakazo_db::vault::providers::refresh_provider_logins(&state.provider_deps(), &scope)
                .await
        {
            tracing::warn!(error = %error.message(), "refresh provider logins failed");
        }
        let rows = list_vault_items(
            &state.pool,
            &state.store,
            state.ring.as_ref(),
            &scope,
            None,
            true,
        )
        .await
        .map_err(vault_rpc_error)?;
        Ok(json!(rows.iter().map(item_dto).collect::<Vec<_>>()))
    })
    .await
}

async fn bots_h(
    State(state): State<VaultPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_vault(&state, &actor, &body, |state, actor, _input| async move {
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(|error| vault_rpc_error(VaultError::Database(error.to_string())))?;
        let spaces = account_vault_spaces(&mut conn, actor.user_id.as_str())
            .await
            .map_err(vault_rpc_error)?;
        let out: Vec<VaultBot> = spaces
            .into_iter()
            .flat_map(|space| {
                space.bots.into_iter().map(move |bot| VaultBot {
                    id: bot.id,
                    name: bot.name,
                    color: bot.color,
                    avatar_set: bot.avatar_set,
                    space_id: space.space_id.clone(),
                    space_name: space.name.clone(),
                    archived: bot.archived,
                })
            })
            .collect();
        Ok(json!(out))
    })
    .await
}

/// A pasted page URL saved under its site (TS
/// `pageUrlOrigin` with userinfo refused, 2,048 chars).
fn page_url_origin(origin: &str) -> Option<String> {
    if origin.encode_utf16().count() > 2048 {
        return None;
    }
    other_site_origin(origin)
}

async fn save_credential(
    state: &VaultPgState,
    scope: &BotSecretScope,
    input: VaultPutInput,
) -> Result<BotSecretMetadata, RpcError> {
    let name = input.destination.name.clone().unwrap_or_default();
    let bots = VaultItemBots {
        all_bots: input.all_bots,
        bot_ids: input.bot_ids.clone(),
    };
    let Some(value) = input.value.clone() else {
        if name.is_empty() {
            return Err(bad_request("A new item needs its value"));
        }
        let relabeled = relabel_vault_item(
            &state.pool,
            scope,
            &name,
            RelabelInput {
                title: input.title.clone(),
                note: input.note.clone(),
                policy: input.policy,
                bots: Some(bots),
                also_on: input.also_on.clone(),
            },
        )
        .await
        .map_err(vault_rpc_error)?;
        if !relabeled {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: "Credential not found".to_string(),
                status: 404,
            });
        }
        return item_dto_by_name(state, scope, &name).await;
    };
    let site = page_url_origin(&input.destination.origin);
    let store = |item_name: String, create_only: bool| {
        let state = state.clone();
        let scope = scope.clone();
        let input = input.clone();
        let value = value.clone();
        let site = site.clone();
        let bots = VaultItemBots {
            all_bots: input.all_bots,
            bot_ids: input.bot_ids.clone(),
        };
        async move {
            let destination = BotSecretDestination {
                name: item_name,
                origin: site.unwrap_or_else(|| input.destination.origin.clone()),
                auth: input.destination.auth.clone(),
            };
            store_bot_secret(
                &state.pool,
                &state.deps(),
                PrepareInput {
                    scope,
                    destination,
                    plaintext: value,
                    create_only,
                    unchanged: None,
                    replaces: None,
                    title: input.title.clone(),
                    note: input.note.clone(),
                    policy: input.policy,
                    also_on: input.also_on.clone(),
                    bots: Some(bots),
                    new_login_only: None,
                    expected_default_vault: None,
                    credential_provider: false,
                },
                None,
            )
            .await
        }
    };
    if !name.is_empty() {
        store(name.clone(), false).await.map_err(vault_rpc_error)?;
        return item_dto_by_name(state, scope, &name).await;
    }
    let destination = BotSecretDestination {
        name: String::new(),
        origin: input.destination.origin.clone(),
        auth: input.destination.auth.clone(),
    };
    let base = match &input.title {
        Some(title) if !title.is_empty() => title.clone(),
        _ => default_vault_item_title(&destination, &value),
    };
    let kind = input.destination.auth.type_str().to_string();
    for attempt in 0..3 {
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(|error| vault_rpc_error(VaultError::Database(error.to_string())))?;
        let fresh = new_vault_item_name(&mut conn, scope, &base, &kind)
            .await
            .map_err(vault_rpc_error)?;
        drop(conn);
        match store(fresh.clone(), true).await {
            Ok(_) => return item_dto_by_name(state, scope, &fresh).await,
            Err(error) if attempt < 2 && error.is_already_saved() => {
                continue;
            }
            Err(error) => return Err(vault_rpc_error(error)),
        }
    }
    unreachable!("the loop returns or errors by the third attempt")
}

async fn put_h(
    State(state): State<VaultPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_vault(&state, &actor, &body, |state, actor, input| async move {
        let parsed: VaultPutInput = serde_json::from_value(input)
            .map_err(|error| bad_request(format!("vault.put input is invalid: {error}")))?;
        let scope = scope_of(&actor, parsed.scope.scope, parsed.every_space);
        let dto = save_credential(&state, &scope, parsed).await?;
        Ok(json!(dto))
    })
    .await
}

#[derive(serde::Deserialize)]
struct RemoveInput {
    #[serde(flatten)]
    scope: rakazo_contracts::bots_secrets::SettingsScopeInput,
    name: String,
}

async fn remove_h(
    State(state): State<VaultPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_vault(&state, &actor, &body, |state, actor, input| async move {
        let parsed: RemoveInput = serde_json::from_value(input)
            .map_err(|error| bad_request(format!("vault.remove input is invalid: {error}")))?;
        let scope = scope_of(&actor, parsed.scope.scope, None);
        let removed = forget_bot_secret(&state.pool, &state.store, &scope, &parsed.name)
            .await
            .map_err(vault_rpc_error)?;
        Ok(json!({ "ok": true, "removed": removed }))
    })
    .await
}
