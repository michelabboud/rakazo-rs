//! Groups over Postgres (ORG-10, ORG-9): the nine serving
//! procedures of the groups mount, with the TS
//! after-care (stop the cancelled runs' computer work,
//! expire their leases, resume routines, signal
//! templates, delete stored files). In Postgres mode
//! the memory vault router serves no group routes at
//! all (`mount` below). TS source:
//! `apps/api/src/routes/bots.ts` groups block.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{
    CreateGroupInput, Group, GroupDetail, GroupIdInput, GroupMember, UpdateGroupInput,
    GROUP_MEMBER_MAX, GROUP_MEMBER_MIN, GROUP_NAME_MAX_LENGTH,
};
use rakazo_contracts::threads::ThreadTarget;
use rakazo_contracts::threads_rpc::ThreadMessagesInput;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::groups::{self, GroupError, GroupFilter, GroupRow, GroupUpdate};
use rakazo_db::secrets::SecretStore;
use rakazo_db::run_teardown;
use rakazo_db::space_changes;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use crate::rpc_computer2::ComputerSupervisor;
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;

/// One PG groups mount: the pool, the computer
/// supervisor the stopped runs tear down through, and
/// the object storage the removed groups' files leave.
#[derive(Clone)]
pub struct GroupsPgState {
    pub pool: PgPool,
    pub supervisor: Arc<dyn ComputerSupervisor>,
    pub artifacts: LocalArtifactStorage,
}

impl GroupsPgState {
    pub fn new(
        pool: PgPool,
        supervisor: Arc<dyn ComputerSupervisor>,
        artifacts: LocalArtifactStorage,
    ) -> Self {
        Self {
            pool,
            supervisor,
            artifacts,
        }
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, supervisor: Arc<dyn ComputerSupervisor>) -> Router {
    build_router(
        GroupsPgState::new(pool, supervisor, LocalArtifactStorage::from_env()),
        None,
    )
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: GroupsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: GroupsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/groups/archive", post(archive_h))
        .route("/rpc/groups/restore", post(restore_h))
        .route("/rpc/groups/remove", post(remove_h))
        .route("/rpc/groups/list", post(list_h))
        .route("/rpc/groups/listArchived", post(list_archived_h))
        .route("/rpc/groups/get", post(get_h))
        .route("/rpc/groups/create", post(create_h))
        .route("/rpc/groups/duplicate", post(duplicate_h))
        .route("/rpc/groups/update", post(update_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves vault without its
/// group routes and its four core procedures (the PG
/// vault mount serves those), plus these nine group
/// procedures; memory mode keeps the seeded vault
/// router whole.
pub fn mount(
    pool: Option<PgPool>,
    supervisor: Arc<dyn ComputerSupervisor>,
    store: Arc<SecretStore>,
    ring: Option<Arc<ContentKeyRing>>,
) -> Router {
    match pool {
        Some(pool) => crate::rpc_vault2::router_without_groups_and_core_vault()
            .merge(crate::rpc_vault_pg::router(pool.clone(), store, ring))
            .merge(router(pool, supervisor)),
        None => crate::rpc_vault2::router(),
    }
}

fn group_id(input: &Value, procedure: &str) -> Result<String, RpcError> {
    let parsed: GroupIdInput = serde_json::from_value(input.clone())
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))?;
    Ok(parsed.group_id.as_str().to_owned())
}

/// The TS answers for the group errors: `IsolationError`
/// is the 404, `ComputerLimitError` the limit bad-request.
fn group_error(error: GroupError) -> RpcError {
    match error {
        GroupError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".to_string(),
            status: 404,
        },
        GroupError::ComputerLimit(limit) => {
            bad_request(format!("User computer limit ({limit}) reached"))
        }
        GroupError::NotFoundMessage(message) => RpcError {
            code: "NOT_FOUND",
            message,
            status: 404,
        },
        GroupError::BeingDeleted => RpcError {
            code: "CONFLICT",
            message: "Space deletion is already in progress".to_string(),
            status: 409,
        },
        GroupError::Paused => RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".to_string(),
            status: 403,
        },
        GroupError::Message(message) => {
            tracing::error!(message, "group procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
        GroupError::Database(error) => {
            tracing::error!(error = %error, "group procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

/// After-commit teardown shared by archive and remove
/// (TS `stopCancelledGroupRuns`): signal and cancel the
/// runs' jobs, tear down their computer work, then expire
/// their leases last. Each step logs and never fails.
async fn stop_and_expire(state: &GroupsPgState, space_id: &str, user_id: &str, work: &rakazo_db::run_teardown::StoppedWork) {
    crate::run_stop::stop_runs(
        &state.pool,
        state.supervisor.as_ref(),
        space_id,
        user_id,
        work,
    )
    .await;
    if let Err(error) = run_teardown::expire_leases(&state.pool, &work.run_ids).await {
        tracing::warn!(error = %error, "group lease expiry failed");
    }
}

async fn archive_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.archive")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let work = groups::archive(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        stop_and_expire(&state, &space_id, &user_id, &work).await;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn restore_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.restore")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let members = groups::restore(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        // Its archived bots came back, and so do the
        // routines archiving them turned off (A4).
        groups::resume_routines_after_restore(&state.pool, &user_id, &members)
            .await
            .map_err(group_error)?;
        if groups::any_shared_as_template(&state.pool, &members)
            .await
            .map_err(group_error)?
        {
            space_changes::publish(
                &state.pool,
                space_changes::DEPLOYMENT_MODEL_SCOPE,
                rakazo_contracts::spaces::SpaceChangeKind::BotTemplates,
            )
            .await;
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn remove_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.remove")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let removed = groups::remove(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        // After commit, in TS order, each step even if an
        // earlier one failed (R4): stop, purge, files,
        // share-secret forgets. Failures are logged.
        stop_and_expire(&state, &space_id, &user_id, &removed.work).await;
        if let Some(memory) = &removed.memory {
            // Seam: MEM-8 purge_cleared_conversation
            tracing::warn!(
                thread_id = %memory.thread_id,
                generation = memory.generation,
                bots = ?memory.bot_ids,
                "removed group's learned memory purge awaits the MEM-8 seam",
            );
        }
        for storage_key in &removed.artifact_keys {
            state.artifacts.remove_bytes(&space_id, storage_key).await;
        }
        if !removed.share_secrets.is_empty() {
            // Seam: forget the share-secret ciphertexts in
            // the remote secret store (lands with the vault
            // secret store, ORG-16).
            tracing::warn!(
                count = removed.share_secrets.len(),
                "removed group's share-secret forget awaits the secret-store seam",
            );
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

// ---------------------------------------------------------------------------
// ORG-9: list, listArchived, get, create, duplicate, update.

fn iso_of(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn stored_id(value: String) -> Result<Id, RpcError> {
    Id::new(value).map_err(|_| {
        group_error(GroupError::Message(
            "stored group identifier is invalid".to_owned(),
        ))
    })
}

/// One read row in the answer shape (G5).
fn to_contract_group(row: GroupRow) -> Result<Group, RpcError> {
    let section_id = match row.section_id {
        Some(section) => Some(stored_id(section)?),
        None => None,
    };
    let mut members = Vec::with_capacity(row.members.len());
    for member in row.members {
        members.push(GroupMember {
            bot_id: stored_id(member.bot_id)?,
            name: member.name,
            color: member.color,
            avatar_set: member.avatar_set,
            status: Some(member.status),
        });
    }
    Ok(Group {
        id: stored_id(row.id)?,
        space_id: stored_id(row.space_id)?,
        name: row.name,
        pinned: row.pinned,
        section_id,
        archived_at: row.archived_at.map(iso_of),
        members,
        thread_id: stored_id(row.thread_id)?,
        preview: row.preview,
        unread: row.unread,
        snoozed_until: Some(row.snoozed_until.map(iso_of)),
        updated_at: iso_of(row.updated_at),
        created_at: iso_of(row.created_at),
    })
}

/// Archived groups for ACC-26 bootstrap (pool-only entry to
/// the same `list_rows` read).
pub(crate) async fn list_archived(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<Vec<Group>, RpcError> {
    let mut conn = pool.acquire().await.map_err(|error| {
        group_error(GroupError::Database(error))
    })?;
    let rows = groups::group_rows(
        &mut conn,
        std::slice::from_ref(&space_id.to_owned()),
        user_id,
        GroupFilter::Archived,
    )
    .await
    .map_err(group_error)?;
    rows.into_iter().map(to_contract_group).collect()
}

async fn list_rows(
    state: &GroupsPgState,
    space_id: &str,
    user_id: &str,
    filter: GroupFilter,
) -> Result<Vec<Group>, RpcError> {
    let mut conn = state.pool.acquire().await.map_err(|error| {
        group_error(GroupError::Database(error))
    })?;
    let rows = groups::group_rows(
        &mut conn,
        std::slice::from_ref(&space_id.to_owned()),
        user_id,
        filter,
    )
    .await
    .map_err(group_error)?;
    rows.into_iter().map(to_contract_group).collect()
}

/// The zod-shaped validation answers (G1, G12): trimmed
/// name of 1 to 80 UTF-16 units; 2 to 10 distinct bots.
fn valid_name(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    let units = trimmed.encode_utf16().count();
    if units == 0 || units > GROUP_NAME_MAX_LENGTH {
        return Err(bad_request("Input validation failed"));
    }
    Ok(trimmed.to_owned())
}

fn valid_bot_ids(ids: &[Id]) -> Result<Vec<String>, RpcError> {
    if ids.len() < GROUP_MEMBER_MIN || ids.len() > GROUP_MEMBER_MAX {
        return Err(bad_request("Input validation failed"));
    }
    let mut out: Vec<String> = Vec::with_capacity(ids.len());
    for id in ids {
        let text = id.as_str().to_owned();
        if out.contains(&text) {
            return Err(bad_request("Input validation failed"));
        }
        out.push(text);
    }
    Ok(out)
}

fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))
}

/// TS `duplicateBotName` (G11): the readable label cut to
/// 75 UTF-16 units (never splitting a pair) plus " copy".
fn duplicate_name(name: &str) -> String {
    let label = rakazo_core::search_text::display_name(name, "");
    if label.is_empty() {
        return String::new();
    }
    let mut cut = String::new();
    let mut units = 0usize;
    for ch in label.chars() {
        let width = ch.len_utf16();
        if units + width > 75 {
            break;
        }
        units += width;
        cut.push(ch);
    }
    format!("{cut} copy")
}

async fn list_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, _input| async move {
        let groups = list_rows(
            &state,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            GroupFilter::Open,
        )
        .await?;
        Ok(serde_json::to_value(groups).unwrap_or(Value::Null))
    })
    .await
}

async fn list_archived_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, _input| async move {
        let groups = list_rows(
            &state,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            GroupFilter::Archived,
        )
        .await?;
        Ok(serde_json::to_value(groups).unwrap_or(Value::Null))
    })
    .await
}

fn pg_store_error(error: crate::store_pg::PgStoreError) -> RpcError {
    use crate::store_pg::PgStoreError;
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
        PgStoreError::Forbidden(message) => RpcError::forbidden(message),
        PgStoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
        PgStoreError::Db(detail) => {
            tracing::warn!(error = %detail, "postgres store error");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
    }
}

async fn get_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: GroupIdInput = parse(&input, "groups.get")?;
        let group_id = parsed.group_id.as_str().to_owned();
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let mut conn = state.pool.acquire().await.map_err(GroupError::Database).map_err(group_error)?;
        let rows = groups::group_rows(
            &mut conn,
            std::slice::from_ref(&space_id),
            &user_id,
            GroupFilter::One(group_id.clone()),
        )
        .await
        .map_err(group_error)?;
        let row = rows.into_iter().next().ok_or_else(|| group_error(GroupError::NotFound))?;
        let group = to_contract_group(row)?;
        // The newest page of the thread, ascending, in the
        // threads/messages shape (G10).
        let store = crate::store_pg::PgStore::new(state.pool.clone());
        let page = store
            .thread_messages(
                &actor,
                &ThreadMessagesInput {
                    target: ThreadTarget {
                        bot_id: None,
                        group_id: Some(group_id),
                    },
                    before: None,
                    include_peer_runs: None,
                    include_peer_receipts: None,
                    around: None,
                },
            )
            .await
            .map_err(pg_store_error)?;
        let messages = serde_json::to_value(page.messages).unwrap_or(Value::Null);
        let detail = GroupDetail {
            group,
            messages: Some(
                messages
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            ),
        };
        Ok(serde_json::to_value(detail).unwrap_or(Value::Null))
    })
    .await
}

async fn create_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: CreateGroupInput = parse(&input, "groups.create")?;
        let name = valid_name(&parsed.name)?;
        let bot_ids = valid_bot_ids(&parsed.bot_ids)?;
        let row = groups::create(
            &state.pool,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &name,
            &bot_ids,
        )
        .await
        .map_err(group_error)?;
        let group = to_contract_group(row)?;
        Ok(serde_json::to_value(group).unwrap_or(Value::Null))
    })
    .await
}

async fn duplicate_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: GroupIdInput = parse(&input, "groups.duplicate")?;
        let group_id = parsed.group_id.as_str().to_owned();
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let mut conn = state.pool.acquire().await.map_err(GroupError::Database).map_err(group_error)?;
        let rows = groups::group_rows(
            &mut conn,
            std::slice::from_ref(&space_id),
            &user_id,
            GroupFilter::One(group_id),
        )
        .await
        .map_err(group_error)?;
        let source = rows.into_iter().next().ok_or_else(|| group_error(GroupError::NotFound))?;
        let name = duplicate_name(&source.name);
        let bot_ids: Vec<String> = source.members.into_iter().map(|m| m.bot_id).collect();
        let row = groups::create(&state.pool, &space_id, &user_id, &name, &bot_ids)
            .await
            .map_err(group_error)?;
        let group = to_contract_group(row)?;
        Ok(serde_json::to_value(group).unwrap_or(Value::Null))
    })
    .await
}

async fn update_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: UpdateGroupInput = parse(&input, "groups.update")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let group_id = parsed.group_id.as_str().to_owned();
        let name = match &parsed.name {
            Some(raw) => Some(valid_name(raw)?),
            None => None,
        };
        let bot_ids = match &parsed.bot_ids {
            Some(ids) => Some(valid_bot_ids(ids)?),
            None => None,
        };
        let expected_bot_ids = match &parsed.expected_bot_ids {
            Some(ids) => {
                if ids.len() > GROUP_MEMBER_MAX {
                    return Err(bad_request("Input validation failed"));
                }
                Some(ids.iter().map(|id| id.as_str().to_owned()).collect())
            }
            None => None,
        };
        // A given section must exist in the space (G12,
        // the TS route's pre-check).
        if let Some(Some(section)) = &parsed.section_id {
            let exists: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM bot_sections WHERE id = $1 AND "spaceId" = $2)"#,
            )
            .bind(section.as_str())
            .bind(&space_id)
            .fetch_one(&state.pool)
            .await
            .map_err(GroupError::Database)
            .map_err(group_error)?;
            if !exists {
                return Err(group_error(GroupError::NotFound));
            }
        }
        let section_id = parsed
            .section_id
            .as_ref()
            .map(|section| section.as_ref().map(|id| id.as_str().to_owned()));
        let updated = groups::update(
            &state.pool,
            &space_id,
            &user_id,
            &group_id,
            GroupUpdate {
                name,
                bot_ids,
                expected_bot_ids,
                pinned: parsed.pinned,
                section_id,
            },
        )
        .await
        .map_err(group_error)?;
        stop_and_expire(&state, &space_id, &user_id, &updated.work).await;
        let group = to_contract_group(updated.group)?;
        Ok(serde_json::to_value(group).unwrap_or(Value::Null))
    })
    .await
}
