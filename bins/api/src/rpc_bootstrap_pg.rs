//! `bootstrap`: the first load (ACC-26), composing the
//! shipped part-builders concurrently — `me` (ACC-3),
//! navigation (ORG-8), archived bots (bots2) and archived
//! groups (ORG-9) — then the active bot's thread snapshot
//! and routines. A paused space refuses before any read
//! (TS `signedIn` middleware; only `spaces.list` is exempt).
//! TS source: apps/api/src/routes/spaces.ts `bootstrap`.

use std::sync::Arc;

use serde_json::Value;

use rakazo_contracts::{
    account::{AppBootstrap, BootstrapInput},
    ids::Id,
    routines::Routine,
};
use rakazo_db::routines::RoutineRepository;

use crate::{
    rpc::RpcError,
    rpc_account_pg::{AccountPg, Call},
    rpc_bots2::{PgBots2Store, bots2_error},
    rpc_groups_pg::list_archived,
    rpc_me_pg::me,
    rpc_rrsm::readable_routines,
    rpc_thread_reads_pg::{SnapshotLoadError, ThreadReadsPgState, snapshot_value_classified},
    store_pg::{PgStore, PgStoreError, roster_avatar_file},
};

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

fn navigation_error(error: PgStoreError) -> RpcError {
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
            tracing::warn!(error = %detail, "bootstrap navigation failed");
            storage_error()
        }
    }
}

fn as_values<T: serde::Serialize>(value: &T) -> Vec<Value> {
    serde_json::from_value(serde_json::to_value(value).unwrap_or(Value::Null))
        .unwrap_or_default()
}

fn to_id(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

/// One bot's thread snapshot and routines, loaded together.
async fn load_thread_and_routines(
    pg: &AccountPg,
    actor: &rakazo_contracts::ids::Actor,
    bot_id: &str,
) -> Result<(Value, Vec<Routine>), SnapshotLoadError> {
    let state = ThreadReadsPgState::new(pg.pool.clone());
    let repo = RoutineRepository::new(pg.pool.clone());
    let space_id = actor.space_id.as_str().to_owned();
    let user_id = actor.user_id.as_str().to_owned();
    let bot = bot_id.to_owned();
    let (snapshot, rows) = tokio::join!(
        snapshot_value_classified(&state, actor, Some(bot.clone()), None),
        async move {
            repo.list_visible(&space_id, &user_id, Some(&bot))
                .await
                .map_err(|error| SnapshotLoadError::Rpc(storage_error_named(error)))
        },
    );
    let snapshot = snapshot?;
    Ok((snapshot, readable_routines(&rows?, "bootstrap")))
}

fn storage_error_named(error: rakazo_db::DbError) -> RpcError {
    tracing::warn!(error = %error, "bootstrap routines failed");
    storage_error()
}

/// Pure active-pick (B8): the requested bot when the roster
/// holds it, else the first bot; `None` on an empty roster.
fn choose_active<'a>(
    bots: &'a [Value],
    requested: Option<&str>,
) -> Option<(usize, &'a Value)> {
    let found = requested.and_then(|id| {
        bots.iter()
            .enumerate()
            .find(|(_, bot)| bot.get("id").and_then(Value::as_str) == Some(id))
    });
    found.or_else(|| bots.first().map(|bot| (0, bot)))
}

fn snapshot_rpc(error: SnapshotLoadError) -> RpcError {
    match error {
        SnapshotLoadError::Rpc(rpc) => rpc,
        SnapshotLoadError::Isolation => RpcError {
            code: "INTERNAL",
            message: "Internal server error".into(),
            status: 500,
        },
    }
}

/// The `bootstrap` procedure over Postgres.
pub(crate) async fn bootstrap(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let parsed: BootstrapInput = if call.input.is_null() {
        BootstrapInput {
            bot_id: None,
            group_id: None,
        }
    } else {
        serde_json::from_value(call.input.clone()).map_err(|error| {
            RpcError::bad_request(format!("bootstrap input is invalid: {error}"))
        })?
    };
    let context = call.context;
    let actor = &context.actor;
    let space_id = actor.space_id.as_str().to_owned();
    let user_id = actor.user_id.as_str().to_owned();

    // Paused refusal before any read (TS `signedIn`).
    let paused: Option<bool> = sqlx::query_scalar(
        r#"SELECT "pausedAt" IS NOT NULL FROM spaces WHERE id = $1"#,
    )
    .bind(&space_id)
    .fetch_optional(&pg.pool)
    .await
    .map_err(|error| {
        tracing::warn!(error = %error, "bootstrap paused check failed");
        storage_error()
    })?;
    if paused == Some(true) {
        return Err(RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".into(),
            status: 403,
        });
    }

    let store = Arc::new(PgStore::new(pg.pool.clone()));
    let bots_store = PgBots2Store::new(store.clone());
    let (me_result, navigation_result, archived_bots_result, archived_groups_result) =
        tokio::join!(
            me(pg, context),
            store.list_spaces(actor, true),
            bots_store.list_archived_bots_pg(actor),
            list_archived(&pg.pool, &space_id, &user_id),
        );
    let me = me_result?;
    let navigation = navigation_result.map_err(navigation_error)?;
    let mut archived_bots = archived_bots_result.map_err(bots2_error)?;
    let mut archived_groups = archived_groups_result?;

    // Archived lists rewrite picture colors to avatar files
    // (the paused branch is unreachable: refused above).
    for bot in &mut archived_bots {
        bot.color = roster_avatar_file(&space_id, &bot.id, &bot.color.clone());
    }
    for group in &mut archived_groups {
        for member in &mut group.members {
            member.color =
                roster_avatar_file(&space_id, member.bot_id.as_str(), &member.color.clone());
        }
    }

    let current = navigation.current;
    let bots = current.bots;
    let groups = current.groups;
    let requested_id = parsed.bot_id.as_ref().map(|id| id.as_str().to_owned());
    let requested_present = requested_id.as_deref().is_some_and(|id| {
        bots.iter()
            .any(|bot| bot.get("id").and_then(Value::as_str) == Some(id))
    });
    let bot_space_id = match &parsed.bot_id {
        Some(id) if !requested_present => rakazo_db::other_space::of_bot(
            &pg.pool,
            &user_id,
            &space_id,
            id.as_str(),
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "bootstrap other-space bot failed");
            storage_error()
        })?
        .map(|found| to_id(&found)),
        _ => None,
    };
    let group_present = parsed
        .group_id
        .as_ref()
        .is_some_and(|gid| groups.iter().any(|group| &group.id == gid));
    let group_space_id = match &parsed.group_id {
        Some(id) if !group_present => rakazo_db::other_space::of_group(
            &pg.pool,
            &user_id,
            &space_id,
            id.as_str(),
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "bootstrap other-space group failed");
            storage_error()
        })?
        .map(|found| to_id(&found)),
        _ => None,
    };

    let (thread, routines) = match choose_active(&bots, requested_id.as_deref()) {
        None => (None, Vec::new()),
        Some((index, entry)) => {
            let bot_id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let entry_thread = entry.get("threadId").cloned();
            match load_thread_and_routines(pg, actor, &bot_id).await {
                Ok((snapshot, routines))
                    if snapshot.get("threadId") == entry_thread.as_ref() =>
                {
                    (Some(snapshot), routines)
                }
                Ok(_) => {
                    // TS eager fallthrough: the loaded thread is
                    // not the roster's, so load once more as-is.
                    let (snapshot, routines) = load_thread_and_routines(pg, actor, &bot_id)
                        .await
                        .map_err(snapshot_rpc)?;
                    (Some(snapshot), routines)
                }
                Err(SnapshotLoadError::Isolation) => {
                    // B8: one repeat with the next bot.
                    let next = bots
                        .iter()
                        .enumerate()
                        .find(|(i, _)| *i != index)
                        .and_then(|(_, bot)| bot.get("id").and_then(Value::as_str))
                        .map(str::to_owned);
                    match next {
                        Some(next_id) => {
                            let (snapshot, routines) =
                                load_thread_and_routines(pg, actor, &next_id)
                                    .await
                                    .map_err(snapshot_rpc)?;
                            (Some(snapshot), routines)
                        }
                        None => return Err(snapshot_rpc(SnapshotLoadError::Isolation)),
                    }
                }
                Err(error) => return Err(snapshot_rpc(error)),
            }
        }
    };

    let out = AppBootstrap {
        me,
        bots,
        groups: as_values(&groups),
        bot_sections: as_values(&current.bot_sections),
        archived_bots: as_values(&archived_bots),
        archived_groups: as_values(&archived_groups),
        thread,
        routines,
        spaces: navigation.spaces,
        first_bot_due: navigation.first_bot_due,
        bot_space_id,
        group_space_id,
    };
    serde_json::to_value(out).map_err(|_| storage_error())
}
